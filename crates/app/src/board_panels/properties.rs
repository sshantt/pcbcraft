//! Board Properties editing: footprint transforms, copper sizes and locks, and the committed
//! length and rotation fields they share. Each returns at most one command for the caller.
use super::{layer_name, property};
use egui::Ui;
use pcbcraft_chrome::{automation, units};

/// Edit one footprint's X, Y, rotation and side in place. Each field submits the full transform
/// through `pcb.set_footprint_transform` once, on release or confirmation, keeping the other
/// values; the caller adds the board and `revision`. Length drafts belong to `view` and
/// `revision`, so another view or a newer revision never submits them. Unchanged values submit nothing.
pub(super) fn footprint_transform(
    ui: &mut Ui,
    footprint: &pcbcraft_engine::board::view::FootprintView<'_>,
    unit: units::Unit,
    view: crate::editor_view::ViewId,
    revision: u64,
) -> Option<(&'static str, serde_json::Value)> {
    let limit = pcbcraft_engine::schematic::MAX_CENTER_NM;
    let handle = format!("footprint_transform:{}:{}", view.0, footprint.id);
    let (mut x, mut y, mut rotation, mut bottom) = (footprint.position.x_nm, footprint.position.y_nm, footprint.rotation, footprint.bottom);
    let mut changed = false;
    ui.label("X");
    if let Some(value) =
        committed_length(ui, ("Footprint X", (view, &footprint.id), Some(&format!("{handle}:x"))), x, -limit..=limit, unit, revision, false)
    {
        (x, changed) = (value, true);
    }
    ui.end_row();
    ui.label("Y");
    if let Some(value) =
        committed_length(ui, ("Footprint Y", (view, &footprint.id), Some(&format!("{handle}:y"))), y, -limit..=limit, unit, revision, false)
    {
        (y, changed) = (value, true);
    }
    ui.end_row();
    ui.label("Rotation");
    if let Some(value) = committed_degrees(ui, ("Footprint rotation", &footprint.id), rotation, &format!("{handle}:rotation")) {
        (rotation, changed) = (value, true);
    }
    ui.end_row();
    ui.label("Side");
    ui.horizontal(|ui| {
        for (key, label, value) in [("top", "Top", false), ("bottom", "Bottom", true)] {
            let response = ui.selectable_label(bottom == value, label);
            automation::publish(ui, &response, format!("{handle}:side:{key}"));
            if response.clicked() && bottom != value {
                (bottom, changed) = (value, true);
            }
        }
    });
    ui.end_row();
    changed.then(|| {
        (
            pcbcraft_engine::SET_FOOTPRINT_TRANSFORM,
            serde_json::json!({"footprint":footprint.id,"x_nm":x,"y_nm":y,"rotation":rotation,"side":if bottom { "back" } else { "front" }}),
        )
    })
}

/// A whole-degree rotation field, 0 through 359 with wrap-around, that keeps its draft while
/// dragged or typed into and returns once on release or confirmation, only when it changed.
fn committed_degrees(ui: &mut Ui, salt: (&str, impl std::hash::Hash + std::fmt::Debug), model: u16, handle: &str) -> Option<u16> {
    let id = ui.scope_id().with(&salt);
    let mut value = ui.data(|data| data.get_temp::<i64>(id)).unwrap_or(i64::from(model));
    let response = ui.add(egui::DragValue::new(&mut value).speed(1.0).suffix("°"));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, true, salt.0));
    automation::publish(ui, &response, handle);
    let commit = response.drag_stopped() || (response.changed() && !response.dragged());
    if response.dragged() || response.has_focus() {
        ui.data_mut(|data| data.insert_temp(id, value));
    } else {
        ui.data_mut(|data| data.remove::<i64>(id));
    }
    let degrees = value.rem_euclid(360) as u16;
    (commit && degrees != model).then_some(degrees)
}

/// Default sizing for editor-authored T-junction teardrops (100% host-width extension, 160% flare cap).
pub(crate) const DEFAULT_JUNCTION_TEARDROP_LENGTH_PCT: u16 = 100;
pub(crate) const DEFAULT_JUNCTION_TEARDROP_WIDTH_PCT: u16 = 160;

/// Derive a deterministic, non-nil, collision-free teardrop UUID for a T-junction `(stem, host)` pair.
pub(crate) fn next_junction_teardrop_id(board: pcbcraft_engine::board::view::BoardView<'_>, stem: uuid::Uuid, host: uuid::Uuid) -> uuid::Uuid {
    let mut seed = stem.as_u128() ^ host.as_u128().rotate_left(17) ^ 0x7ea2_d00d_0000_0001_u128;
    loop {
        if seed == 0 {
            seed = 1;
        }
        let id = uuid::Uuid::from_u128(seed);
        let used = board.teardrops().binary_search_by_key(&id, |r| r.id).is_ok()
            || board.tracks().binary_search_by_key(&id, |t| t.id).is_ok()
            || board.vias().binary_search_by_key(&id, |v| v.id).is_ok();
        if !used {
            return id;
        }
        seed = seed.wrapping_add(1);
    }
}

/// Build the `pcb.edit_teardrops` payload for adding one T-junction teardrop through the shared command.
pub(crate) fn add_junction_teardrop_params(board: pcbcraft_engine::board::view::BoardView<'_>, stem: uuid::Uuid, host: uuid::Uuid) -> serde_json::Value {
    let id = next_junction_teardrop_id(board, stem, host);
    serde_json::json!({
        "edits": {
            "add": [],
            "add_junctions": [{
                "id": id,
                "host_track": host,
                "track": stem,
                "parameters": {
                    "length": {"percent": DEFAULT_JUNCTION_TEARDROP_LENGTH_PCT},
                    "width_pct": DEFAULT_JUNCTION_TEARDROP_WIDTH_PCT,
                    "max_length_nm": null,
                    "max_width_nm": null
                }
            }],
            "remove": []
        }
    })
}

/// Build the `pcb.edit_teardrops` payload for adding one width-change taper through the shared command.
pub(crate) fn add_width_change_taper_params(
    board: pcbcraft_engine::board::view::BoardView<'_>,
    first: uuid::Uuid,
    second: uuid::Uuid,
) -> serde_json::Value {
    let id = next_junction_teardrop_id(board, first, second);
    serde_json::json!({
        "edits": {
            "add": [],
            "add_width_changes": [{
                "id": id,
                "track": first,
                "other_track": second
            }],
            "remove": []
        }
    })
}

/// Find an eligible T-junction `(stem_id, host_id)` for two selected tracks without an existing teardrop.
pub(crate) fn eligible_junction_pair(
    board: pcbcraft_engine::board::view::BoardView<'_>,
    a: &pcbcraft_engine::board::track::Track,
    b: &pcbcraft_engine::board::track::Track,
) -> Option<(uuid::Uuid, uuid::Uuid)> {
    let (stem, host) = pcbcraft_engine::board::teardrop::junction_pair(a, b)?;
    let exists = board.teardrops().iter().any(|r| r.host_track == Some(host) && r.track == stem);
    (!exists).then_some((stem, host))
}

/// Find an eligible width-change pair `(narrow_id, wide_id)` for two selected tracks without an existing taper.
pub(crate) fn eligible_width_change_pair(
    board: pcbcraft_engine::board::view::BoardView<'_>,
    a: &pcbcraft_engine::board::track::Track,
    b: &pcbcraft_engine::board::track::Track,
) -> Option<(uuid::Uuid, uuid::Uuid)> {
    let (narrow, wide) = pcbcraft_engine::board::teardrop::width_change_pair(a, b)?;
    let pair = (narrow.min(wide), narrow.max(wide));
    let exists = board.teardrops().iter().any(|r| {
        r.width_change.is_some_and(|w| {
            let existing = (r.track.min(w.other_track), r.track.max(w.other_track));
            existing == pair
        })
    });
    (!exists).then_some((narrow, wide))
}

/// Summarize saved teardrops for Board Properties (total plus via / T-junction / width-change counts).
pub(super) fn teardrop_summary(records: &[pcbcraft_engine::board::teardrop::Record]) -> String {
    if records.is_empty() {
        return "0".into();
    }
    let junctions = records.iter().filter(|r| r.host_track.is_some()).count();
    let width_changes = records.iter().filter(|r| r.width_change.is_some()).count();
    let vias = records.len().saturating_sub(junctions).saturating_sub(width_changes);
    let mut parts = Vec::new();
    if vias > 0 {
        parts.push(format!("{vias} via"));
    }
    if junctions > 0 {
        parts.push(format!("{junctions} T-junction"));
    }
    if width_changes > 0 {
        parts.push(format!("{width_changes} width-change"));
    }
    format!("{} ({})", records.len(), parts.join(", "))
}

/// Formats a teardrop's length, width percentage, and optional caps for inspector display.
fn format_teardrop_params(params: pcbcraft_engine::board::teardrop::Parameters, unit: units::Unit) -> String {
    let length = match params.length {
        pcbcraft_engine::board::teardrop::Length::Percent(pct) => format!("{pct}%"),
        pcbcraft_engine::board::teardrop::Length::Nanometres(nm) => units::label(nm, unit),
    };
    let mut text = format!("len {length}, width {}%", params.width_pct);
    if let Some(cap) = params.max_length_nm {
        text.push_str(&format!(", max len {}", units::label(cap, unit)));
    }
    if let Some(cap) = params.max_width_nm {
        text.push_str(&format!(", max width {}", units::label(cap, unit)));
    }
    text
}

/// Renders one saved teardrop entry with kind, layer, parameters, short ID, and a Remove button.
fn teardrop_item_ui(
    ui: &mut Ui,
    target: pcbcraft_engine::board::view::BoardView<'_>,
    record: &pcbcraft_engine::board::teardrop::Record,
    unit: units::Unit,
    handle_prefix: &str,
    enabled: bool,
) -> Option<(&'static str, serde_json::Value)> {
    let layers = target.layers();
    let layer = target
        .tracks()
        .binary_search_by_key(&record.track, |t| t.id)
        .ok()
        .and_then(|idx| layers.iter().find(|l| l.id == target.tracks()[idx].layer))
        .map(|l| layer_name(l, &layers))
        .unwrap_or("Unknown layer");
    let kind = if record.host_track.is_some() {
        "T-junction"
    } else if record.width_change.is_some() {
        if record.width_change_is_stale(target) { "Width-change (stale)" } else { "Width-change" }
    } else {
        "Via"
    };
    let id_str = record.id.to_string();
    let short_id = &id_str[..8];
    let params_text = format_teardrop_params(record.parameters, unit);
    let summary = format!("{kind} ({layer}, {params_text}) [{short_id}]");
    let attachment = match (record.via, record.host_track, record.width_change) {
        (Some(via), _, _) => format!("Via: {via}"),
        (_, Some(host), _) => format!("Host track: {host}"),
        (_, _, Some(width)) => format!("Other track: {}", width.other_track),
        _ => String::new(),
    };
    let tooltip = format!("{kind} teardrop\nID: {id_str}\nStem track: {}\n{attachment}\nLayer: {layer}\nParameters: {params_text}", record.track);
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::Label::new(summary).wrap()).on_hover_text(tooltip);
        let remove = ui
            .add_enabled_ui(enabled, |ui| {
                let button = ui.small_button("Remove");
                button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, format!("Remove teardrop {short_id}")));
                button
            })
            .inner;
        automation::publish(ui, &remove, format!("{handle_prefix}:remove_teardrop:{id_str}"));
        if remove.clicked() {
            action = Some((
                pcbcraft_engine::board::teardrop::EDIT_TEARDROPS,
                serde_json::json!({"edits":{"add":[],"remove":[record.id]}}),
            ));
        }
    });
    action
}

/// Board-level teardrop inspection and one-click recovery when nothing is selected.
pub(super) fn board_teardrops_section(
    ui: &mut Ui,
    target: pcbcraft_engine::board::view::BoardView<'_>,
    unit: units::Unit,
    view: crate::editor_view::ViewId,
    enabled: bool,
) -> Option<(&'static str, serde_json::Value)> {
    const MAX_SHOWN: usize = 64;
    let records = target.teardrops();
    if records.is_empty() {
        return None;
    }
    let mut action = None;
    let prefix = format!("board_properties:{}", view.0);
    ui.separator();
    ui.horizontal(|ui| {
        ui.strong("Saved Teardrops");
        let remove_all = ui.add_enabled_ui(enabled, |ui| pcbcraft_chrome::controls::button(ui, "Remove All Teardrops")).inner;
        automation::publish(ui, &remove_all, format!("{prefix}:remove_all_teardrops"));
        if remove_all.clicked() {
            let ids: Vec<_> = records.iter().map(|r| r.id).collect();
            action = Some((
                pcbcraft_engine::board::teardrop::EDIT_TEARDROPS,
                serde_json::json!({"edits":{"add":[],"remove":ids}}),
            ));
        }
    });
    egui::ScrollArea::vertical().id_salt(("board_teardrops_list", view)).max_height(160.0).show(ui, |ui| {
        for record in records.iter().take(MAX_SHOWN) {
            if let Some(edit) = teardrop_item_ui(ui, target, record, unit, &prefix, enabled)
                && action.is_none()
            {
                action = Some(edit);
            }
        }
        if records.len() > MAX_SHOWN {
            ui.label(format!("+{} more teardrops (use Remove All Teardrops to clear all)", records.len() - MAX_SHOWN));
        }
    });
    action
}

/// Property controls return domain edits or a captured chooser request to their owning view.
pub(super) enum CopperAction {
    Command(&'static str, serde_json::Value),
    ChooseViaNet(Vec<uuid::Uuid>),
}

/// Inspect selected copper and atomically change its lock state; locked or mixed-locked selections keep sizes read-only.
/// Returns at most one command or a net-chooser request. The caller adds the board and `revision`
/// to commands and captures the selection for chooser requests. Length drafts belong to `view`,
/// `revision` and the whole selection.
/// Committed numeric fields take priority over a simultaneous net-chooser request.
/// Mixed track widths show the first width and set all of them; vias
/// of different sizes show "Mixed" and stay read-only, since each via field sends both sizes.
pub(super) fn copper_properties(
    ui: &mut Ui,
    target: pcbcraft_engine::board::view::BoardView<'_>,
    selected: &std::collections::BTreeSet<uuid::Uuid>,
    unit: units::Unit,
    view: crate::editor_view::ViewId,
    revision: u64,
    net_choices: &[crate::board_net_choice::NetChoice],
) -> Option<CopperAction> {
    use pcbcraft_engine::board::track::{MAX_VIA_DIAMETER_NM, MAX_WIDTH_NM, MIN_VIA_DRILL_NM, MIN_WIDTH_NM};
    let tracks: Vec<_> = target.tracks().iter().filter(|track| selected.contains(&track.id)).collect();
    let vias: Vec<_> = target.vias().iter().filter(|via| selected.contains(&via.id)).collect();
    // The whole selection: a draft typed for some tracks never applies to a grown selection.
    let salt = (view, selected);
    let selection = egui::Id::unique((target.target, selected)).value();
    let handle = format!("copper_properties:{}:{selection:016x}", view.0);
    let mut edit = None;
    property(ui, "Selected tracks", &tracks.len().to_string());
    property(ui, "Selected vias", &vias.len().to_string());
    let any_locked = tracks.iter().any(|track| track.locked) || vias.iter().any(|via| via.locked);
    let all_locked = tracks.iter().all(|track| track.locked) && vias.iter().all(|via| via.locked);
    let mut lock = if all_locked {
        "Locked"
    } else if any_locked {
        "Mixed"
    } else {
        "Unlocked"
    };
    let original_lock = lock;
    let lock_hint = match (tracks.is_empty(), vias.is_empty()) {
        (false, true) => "Lock a track to keep it",
        (true, false) => "Lock a via to keep it",
        _ => "Lock a track or via to keep it",
    };
    ui.label("Lock").on_hover_text(lock_hint);
    let response = pcbcraft_chrome::controls::Choice::from_id_salt(("copper_lock", salt)).selected_text(lock).show_ui(ui, |ui| {
        for (key, label) in [("unlocked", "Unlocked"), ("locked", "Locked")] {
            let option = ui.selectable_value(&mut lock, label, label);
            automation::publish(ui, &option, format!("{handle}:lock:{key}"));
        }
    });
    response.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, ui.is_enabled(), "Copper lock"));
    let lock_response = response.response.on_hover_text(lock_hint);
    automation::publish(ui, &lock_response, format!("{handle}:lock"));
    ui.end_row();
    if lock != original_lock {
        let mut params = serde_json::json!({"locked":lock == "Locked"});
        if !tracks.is_empty() {
            params["tracks"] = serde_json::json!(tracks.iter().map(|track| track.id).collect::<Vec<_>>());
        }
        if !vias.is_empty() {
            params["vias"] = serde_json::json!(vias.iter().map(|via| via.id).collect::<Vec<_>>());
        }
        return Some(CopperAction::Command(pcbcraft_engine::SET_COPPER_LOCKED, params));
    }
    if let Some(first) = tracks.first() {
        let layers = target.layers();
        if tracks.iter().all(|track| track.layer == first.layer)
            && let Some(layer) = layers.iter().find(|layer| layer.id == first.layer)
        {
            property(ui, "Layer", layer_name(layer, &layers));
        }
        ui.label("Width");
        // With mixed widths, an entered value equal to the first width still sets every track.
        let mixed = tracks.iter().any(|track| track.width_nm != first.width_nm);
        if let Some(width) = ui
            .add_enabled_ui(!any_locked, |ui| {
                committed_length(
                    ui,
                    ("Selected track width", salt, Some(&format!("{handle}:width"))),
                    first.width_nm,
                    MIN_WIDTH_NM..=MAX_WIDTH_NM,
                    unit,
                    revision,
                    mixed,
                )
            })
            .inner
        {
            edit = Some((
                pcbcraft_engine::SET_TRACK_WIDTH,
                serde_json::json!({"tracks":tracks.iter().map(|t| t.id).collect::<Vec<_>>(),"width_nm":width}),
            ));
        }
        ui.end_row();
    }
    if let Some(first) = vias.first() {
        let choices = net_choices;
        let current = if vias.iter().any(|v| v.net_assignment != first.net_assignment) {
            "Mixed".to_owned()
        } else if let Some(address) = first.net_assignment {
            let state = target.via_net_state(address);
            choices.iter().find(|c| c.id == Some(address.net)).map_or_else(
                || format!("{} ({state})", address.net),
                |c| if state == "active" { c.label.clone() } else { format!("{} ({state})", c.label) },
            )
        } else {
            "Automatic".to_owned()
        };
        ui.label("Net");
        let net = ui.add_enabled_ui(!any_locked, |ui| crate::board_net_choice::trigger(ui, "Via net", &current)).inner;
        automation::publish(ui, &net, format!("{handle}:via_net"));
        if net.clicked() {
            // Focus loss may have committed Width earlier in this frame. Publish that edit
            // first; a subsequent click opens the chooser against its resulting revision.
            return Some(match edit {
                Some((command, params)) => CopperAction::Command(command, params),
                None => CopperAction::ChooseViaNet(vias.iter().map(|v| v.id).collect()),
            });
        }
        ui.end_row();
        if let Some(action) = via_protection(ui, &vias, &handle, salt) {
            // As with Net, a width committed earlier in this frame is published first.
            return Some(match edit {
                Some((command, params)) => CopperAction::Command(command, params),
                None => action,
            });
        }
    }
    if let Some(first) = vias.first()
        && !vias.iter().all(|via| (via.diameter_nm, via.drill_nm) == (first.diameter_nm, first.drill_nm))
    {
        // One field would overwrite the other dimension on every via; select matching vias to edit.
        property(ui, "Via pad", "Mixed");
        property(ui, "Via drill", "Mixed");
    } else if let Some(first) = vias.first() {
        let ids: Vec<_> = vias.iter().map(|via| via.id).collect();
        ui.label("Via pad");
        if let Some(pad) = ui
            .add_enabled_ui(!any_locked, |ui| {
                // The pad must stay larger than the drill; a smaller pad is refused rather than
                // silently shrinking the drill, matching the drill field's own limit.
                committed_length(
                    ui,
                    ("Selected via pad", salt, Some(&format!("{handle}:via_pad"))),
                    first.diameter_nm,
                    first.drill_nm + 1..=MAX_VIA_DIAMETER_NM,
                    unit,
                    revision,
                    false,
                )
            })
            .inner
        {
            edit = Some((pcbcraft_engine::SET_VIA_SIZE, serde_json::json!({"vias":ids,"via_diameter_nm":pad,"via_drill_nm":first.drill_nm})));
        }
        ui.end_row();
        ui.label("Via drill");
        if let Some(drill) = ui
            .add_enabled_ui(!any_locked, |ui| {
                committed_length(
                    ui,
                    ("Selected via drill", salt, Some(&format!("{handle}:via_drill"))),
                    first.drill_nm,
                    MIN_VIA_DRILL_NM..=first.diameter_nm - 1,
                    unit,
                    revision,
                    false,
                )
            })
            .inner
        {
            edit = Some((pcbcraft_engine::SET_VIA_SIZE, serde_json::json!({"vias":ids,"via_diameter_nm":first.diameter_nm,"via_drill_nm":drill})));
        }
        ui.end_row();
    }
    let attached: Vec<_> = target
        .teardrops()
        .iter()
        .filter(|r| {
            selected.contains(&r.track)
                || r.host_track.is_some_and(|host| selected.contains(&host))
                || r.width_change.is_some_and(|width| selected.contains(&width.other_track))
                || r.via.is_some_and(|via| selected.contains(&via))
        })
        .collect();
    if !attached.is_empty() {
        ui.label("Teardrops");
        ui.vertical(|ui| {
            for record in attached.iter().take(16) {
                if let Some(cmd) = teardrop_item_ui(ui, target, record, unit, &handle, ui.is_enabled())
                    && edit.is_none()
                {
                    edit = Some(cmd);
                }
            }
            if attached.len() > 16 {
                ui.label(format!("+{} more attached teardrops", attached.len() - 16));
            }
        });
        ui.end_row();
    }
    if tracks.len() == 2
        && vias.is_empty()
        && let Some((stem, host)) = eligible_junction_pair(target, tracks[0], tracks[1])
    {
        ui.label("T-junction");
        let add = pcbcraft_chrome::controls::button(ui, "Add T-junction Teardrop");
        automation::publish(ui, &add, format!("{handle}:add_junction_teardrop"));
        if add.clicked() && edit.is_none() {
            edit = Some((pcbcraft_engine::board::teardrop::EDIT_TEARDROPS, add_junction_teardrop_params(target, stem, host)));
        }
        ui.end_row();
    }
    if tracks.len() == 2
        && vias.is_empty()
        && let Some((narrow, wide)) = eligible_width_change_pair(target, tracks[0], tracks[1])
    {
        ui.label("Width-change");
        let add = pcbcraft_chrome::controls::button(ui, "Add Width-Change Taper");
        automation::publish(ui, &add, format!("{handle}:add_width_change_taper"));
        if add.clicked() && edit.is_none() {
            edit = Some((pcbcraft_engine::board::teardrop::EDIT_TEARDROPS, add_width_change_taper_params(target, narrow, wide)));
        }
        ui.end_row();
    }
    edit.map(|(command, params)| CopperAction::Command(command, params))
}

/// Choose the protection of the selected vias: the board default or one IPC-4761 based value.
/// Differing values show "Mixed". Choosing a value that every selected via already has submits
/// nothing. Locked vias stay editable because protection changes no copper. Publishes
/// `{handle}:via_protection` and one `{handle}:via_protection:{value}` target per choice, with
/// `board_default` for following the board default.
fn via_protection(
    ui: &mut Ui,
    vias: &[&pcbcraft_engine::board::track::Via],
    handle: &str,
    salt: impl std::hash::Hash + std::fmt::Debug,
) -> Option<CopperAction> {
    use pcbcraft_engine::board::via_protection::ViaProtection;
    let first = vias.first()?;
    // `None` is a mixed selection; `Some(None)` follows the board default.
    let mut protection = vias.iter().all(|via| via.protection == first.protection).then_some(first.protection);
    let original = protection;
    let shown = match protection {
        None => "Mixed",
        Some(None) => "Board default",
        Some(Some(value)) => value.label(),
    };
    ui.label("Protection");
    let response = pcbcraft_chrome::controls::Choice::from_id_salt(("via_protection", salt)).selected_text(shown).show_ui(ui, |ui| {
        let option = ui.selectable_value(&mut protection, Some(None), "Board default");
        automation::publish(ui, &option, format!("{handle}:via_protection:board_default"));
        for value in ViaProtection::ALL {
            let option = ui.selectable_value(&mut protection, Some(Some(value)), value.label());
            automation::publish(ui, &option, format!("{handle}:via_protection:{}", value.as_str()));
        }
    });
    response.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, ui.is_enabled(), "Via protection"));
    automation::publish(ui, &response.response, format!("{handle}:via_protection"));
    ui.end_row();
    if protection == original {
        return None;
    }
    let chosen = protection?;
    Some(CopperAction::Command(
        pcbcraft_engine::SET_VIA_PROTECTION,
        serde_json::json!({"vias":vias.iter().map(|via| via.id).collect::<Vec<_>>(),"protection":chosen.map(ViaProtection::as_str)}),
    ))
}

/// An in-progress length edit, tied to the model value, display unit and project revision it
/// started from, and to a field shown in every pass since. A changed selection or view, any
/// other edit (including a peer's), undo or a unit switch discards it instead of submitting
/// stale text against the new revision.
#[derive(Clone, Debug)]
struct LengthDraft {
    text: String,
    model_nm: i64,
    unit: units::Unit,
    revision: u64,
    pass: u64,
    edited: bool,
    error: Option<String>,
}

/// A length text field using the shared parser: it shows exact editable text in the display unit,
/// accepts `mil`, `mm` or `in` suffixes over that default, and returns whole nanometres once, when
/// focus leaves with changed text that parses inside `range`. Untouched text never re-parses, so
/// no rounding reaches the model. Escape restores the model value; invalid or out-of-range text
/// stays editable with an error and submits nothing. A draft from an earlier `revision`, or one
/// whose field was hidden for a pass, is dropped unsubmitted. When `mixed`, the shown model value
/// stands for several differing values, so any edited text that parses is returned, even text
/// equal to it; untouched text still submits nothing. The salt's name is the accessible label.
fn committed_length(
    ui: &mut Ui,
    field: (&str, impl std::hash::Hash + std::fmt::Debug, Option<&str>),
    model_nm: i64,
    range: std::ops::RangeInclusive<i64>,
    unit: units::Unit,
    revision: u64,
    mixed: bool,
) -> Option<i64> {
    let (label, salt, handle) = field;
    let id = ui.scope_id().with((label, salt));
    let shown = units::edit_label(model_nm, unit);
    let pass = ui.ctx().cumulative_pass_nr();
    let fresh = || LengthDraft { text: shown.clone(), model_nm, unit, revision, pass, edited: false, error: None };
    let mut draft = ui
        .data(|data| data.get_temp::<LengthDraft>(id))
        .filter(|d| (d.model_nm, d.unit, d.revision) == (model_nm, unit, revision) && d.pass + 1 >= pass)
        .unwrap_or_else(fresh);
    draft.pass = pass;
    let mut committed = None;
    ui.vertical(|ui| {
        let response = pcbcraft_chrome::controls::text(ui, &mut draft.text).accessible_name(label);
        if let Some(handle) = handle {
            pcbcraft_chrome::automation::publish(ui, &response, handle);
        }
        if response.gained_focus() {
            // Like the spin fields this replaces, focusing selects the value so typing overwrites it.
            let mut state = egui::TextEdit::load_state(ui.ctx(), response.id).unwrap_or_default();
            state.cursor.set_char_range(Some(egui::text::CCursorRange::select_all_str(&draft.text)));
            state.store(ui.ctx(), response.id);
        }
        if response.changed() {
            (draft.edited, draft.error) = (true, None);
        }
        // egui drops focus on Escape before this frame's shortcuts run, so the board would also
        // clear its selection. Keep Escape for the field instead: it restores the model value.
        let escaped = response.has_focus() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if response.has_focus() && !escaped {
            let filter = egui::EventFilter { horizontal_arrows: true, vertical_arrows: true, escape: true, ..Default::default() };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, filter));
        }
        if escaped {
            response.surrender_focus();
            draft = fresh();
        } else if response.lost_focus() {
            if !draft.edited || (draft.text == shown && !mixed) {
                draft = fresh();
            } else {
                match units::parse_length(&draft.text, unit) {
                    Err(error) => draft.error = Some(error.to_string()),
                    Ok(nm) if !range.contains(&nm) => {
                        draft.error = Some(format!("Enter {} to {}", units::label(*range.start(), unit), units::label(*range.end(), unit)));
                    }
                    Ok(nm) => {
                        committed = (nm != model_nm || mixed).then_some(nm);
                        draft = fresh();
                    }
                }
            }
        }
        if let Some(error) = &draft.error {
            ui.label(pcbcraft_chrome::shell::error(error.as_str()));
        }
        if response.has_focus() || draft.text != shown || draft.error.is_some() {
            ui.data_mut(|data| data.insert_temp(id, draft.clone()));
        } else {
            ui.data_mut(|data| data.remove::<LengthDraft>(id));
        }
    });
    committed
}

/// Zone dimensions reuse the same unit-aware, revision-bound commit policy as copper widths.
pub(crate) fn zone_length(ui: &mut Ui, field: (&str, uuid::Uuid, &str), value: i64, unit: units::Unit, revision: u64) -> Option<i64> {
    let (label, zone, handle) = field;
    committed_length(
        ui,
        (label, zone, Some(handle)),
        value,
        pcbcraft_engine::board::track::MIN_WIDTH_NM..=pcbcraft_engine::board::track::MAX_WIDTH_NM,
        unit,
        revision,
        false,
    )
}
