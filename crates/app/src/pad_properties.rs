//! Shared pad-stack fields for reusable footprints and placed-pad overrides.

use egui::{Id, Ui};
use pcbcraft_chrome::{automation, controls, properties, units::Unit};
use pcbcraft_engine::{
    board::{
        definition::{CopperBinding, PadShape, RectPad},
        pad_process::Process,
        padstack::{CopperOverride, CopperSelector, LayerFeature, OffsetLand, PadStack},
        setup::Stratum,
        view::BoardView,
    },
    schematic::Point,
};
use serde_json::{Value, json};

/// Encode an edited placed pad for `pcb.set_pad_properties`, using an explicit empty
/// `Process` (`{}`) when clearing a footprint pad's mask/paste-only `default.process` back
/// to "From rule" so it is not confused with a geometry-only override that inherits `default`.
pub(super) fn placed_payload(draft: &RectPad, default: &RectPad) -> RectPad {
    let mut pad = draft.clone();
    if pad.process.is_none() && default.process.is_some() {
        pad.process = Some(Process::default());
    }
    pad
}

/// Read and stage the selected pad's board-local properties until Apply or Reset.
pub(super) fn placed(
    ui: &mut Ui,
    board: BoardView<'_>,
    address: (&str, &str),
    unit: Unit,
    view: crate::editor_view::ViewId,
    revision: u64,
    enabled: bool,
) -> Option<Value> {
    let (footprint, number) = address;
    let handle = format!("pad_inspector:{}:{footprint}:{number}", view.0);
    let auth = board.pad_properties(footprint, number)?;
    let initial = auth.editable();
    let id = ui.make_persistent_id(("pad-properties", board.target.board, footprint, number));
    let mut draft = ui
        .data_mut(|data| data.get_temp::<(u64, RectPad)>(id))
        .filter(|(captured, _)| *captured == revision)
        .map_or_else(|| initial.clone(), |(_, pad)| pad);
    let placement = board.footprint(footprint)?;
    let layers = layer_choices(board, placement.bottom);
    let mut action = None;
    properties::identity(ui, "Pad Properties", &format!("{} · Pad {number}", placement.reference));
    ui.label(if auth.overridden { "Board override" } else { "Footprint default" });
    ui.add_enabled_ui(enabled && !auth.locked, |ui| {
        egui::ScrollArea::vertical().id_salt(id).max_height(440.).show(ui, |ui| {
            default_fields(ui, id, &mut draft, unit, &handle);
            stack_fields(ui, id.with("stack"), &mut draft, unit, Some(&layers), Some(auth.inherited_process), true, Some(&handle));
        });
        ui.horizontal_wrapped(|ui| {
            let apply = ui.add_enabled_ui(draft != initial, |ui| controls::button(ui, "Apply")).inner;
            automation::publish(ui, &apply, format!("{handle}:apply"));
            if apply.clicked() {
                action = Some(json!({"footprint":footprint,"pad":number,"properties":placed_payload(&draft, auth.default)}));
            }
            if auth.overridden {
                let reset = controls::button(ui, "Reset to footprint");
                automation::publish(ui, &reset, format!("{handle}:reset"));
                if reset.clicked() {
                    action = Some(json!({"footprint":footprint,"pad":number,"properties":null}));
                }
            }
        });
    });
    ui.data_mut(|data| data.insert_temp(id, (revision, draft)));
    action
}

/// Name each physical copper layer while keeping library selectors relative to mounting.
pub(super) fn layer_choices(board: BoardView<'_>, bottom: bool) -> Vec<(CopperSelector, String)> {
    board.setup().map_or_else(Vec::new, |setup| {
        let order: Vec<_> = setup
            .stackup()
            .strata
            .iter()
            .filter_map(|stratum| match stratum {
                Stratum::Copper { layer, .. } => Some(*layer),
                _ => None,
            })
            .collect();
        let count = order.len();
        order
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let relative = if bottom { count - 1 - index } else { index };
                let selector = match relative {
                    0 => CopperSelector::Mounting,
                    n if n + 1 == count => CopperSelector::Opposite,
                    n => CopperSelector::Inner { index: n as u8 },
                };
                let label = setup.layers().iter().find(|layer| layer.id == *id)?.name.clone();
                Some((selector, label))
            })
            .collect()
    })
}

/// Edit the shared copper land and the physical drill, independently of the chosen layer.
pub(super) fn default_fields(ui: &mut Ui, id: Id, draft: &mut RectPad, unit: Unit, handle: &str) {
    let mut default = OffsetLand { geometry: draft.land(), offset: Point { x_nm: 0, y_nm: 0 } };
    ui.label("Default copper land");
    land_fields(ui, id.with("default"), &mut default, unit, false, Some(&format!("{handle}:default")));
    draft.width_nm = default.geometry.width_nm;
    draft.height_nm = default.geometry.height_nm;
    draft.shape = default.geometry.shape;
    draft.rotation = default.geometry.rotation;
    draft.corner_radius_nm = default.geometry.corner_radius_nm;
    if let Some(diameter) = &mut draft.drill_nm {
        length(ui, "Drill diameter", diameter, unit, false, Some(&format!("{handle}:drill")));
    }
}

/// The local geometry for the currently selected copper and process layers.
pub(super) struct StackPreview {
    pub(super) land: Option<OffsetLand>,
    pub(super) opening: Option<OffsetLand>,
}

/// Edit layer overrides and mask/paste expansion using either the placed board's named layers or reusable selectors.
#[allow(clippy::too_many_arguments)]
pub(super) fn stack_fields(
    ui: &mut Ui,
    id: Id,
    pad: &mut RectPad,
    unit: Unit,
    board_layers: Option<&[(CopperSelector, String)]>,
    inherited_process: Option<Process>,
    show_process: bool,
    handle: Option<&str>,
) -> StackPreview {
    let default_layers = || {
        let mut layers = vec![(CopperSelector::Mounting, "Mounting copper".into())];
        if pad.copper == CopperBinding::AllCopper {
            layers.push((CopperSelector::Opposite, "Opposite copper".into()));
            layers.extend((1..=62).map(|index| (CopperSelector::Inner { index }, format!("Inner {index} from mounting"))));
        }
        layers
    };
    let library_layers = board_layers.is_none().then(default_layers);
    let layers = board_layers.or(library_layers.as_deref()).unwrap_or_default();
    let layers: Vec<_> =
        layers.iter().filter(|(selector, _)| pad.copper == CopperBinding::AllCopper || *selector == CopperSelector::Mounting).collect();
    let original = pad.clone();
    let default = OffsetLand { geometry: pad.land(), offset: Point { x_nm: 0, y_nm: 0 } };
    let mut editable = pad.clone();
    editable.adopt_legacy_stack();
    let mut stack = editable.pad_stack.take().map_or_else(PadStack::default, |stack| *stack);
    ui.separator();
    ui.label("Layer overrides");
    let mut land = Some(default.clone());
    if !layers.is_empty() && pad.plated_slot.is_none() {
        let keys: Vec<_> = layers
            .iter()
            .map(|(layer, _)| match layer {
                CopperSelector::Mounting => "mounting".to_owned(),
                CopperSelector::Opposite => "opposite".to_owned(),
                CopperSelector::Inner { index } => format!("inner:{index}"),
            })
            .collect();
        let choices: Vec<_> = keys.iter().zip(&layers).map(|(key, (_, label))| (key.as_str(), label.clone())).collect();
        let mut selected = ui.data_mut(|data| data.get_temp::<String>(id)).filter(|key| keys.contains(key)).unwrap_or_else(|| keys[0].clone());
        let selector = handle.map(|handle| format!("{handle}:copper_layer"));
        choice(ui, "Copper layer", id.with("copper"), &mut selected, &choices, selector.as_deref());
        let (layer, _) = layers[keys.iter().position(|key| *key == selected).unwrap_or_default()];
        let previous = stack.copper.iter().find(|entry| entry.layer == *layer).map(|entry| entry.feature.clone());
        let mut next = previous.clone();
        let scope = handle.map(|handle| format!("{handle}:copper:{selected}"));
        feature_fields(
            ui,
            id.with(("feature", selected.as_str())),
            ("Copper land", scope.as_deref()),
            &mut next,
            default.clone(),
            unit,
            pad.copper == CopperBinding::AllCopper,
        );
        land = preview_feature(next.clone(), default.clone());
        if next != previous {
            stack.copper.retain(|entry| entry.layer != *layer);
            if let Some(feature) = next {
                stack.copper.push(CopperOverride { layer: *layer, feature });
                stack.copper.sort_by_key(|entry| entry.layer);
            }
        }
        ui.data_mut(|data| data.insert_temp(id, selected));
    }
    let aperture_choices = [
        ("mounting_mask", "Mounting mask".into()),
        ("opposite_mask", "Opposite mask".into()),
        ("mounting_paste", "Mounting paste".into()),
        ("opposite_paste", "Opposite paste".into()),
    ];
    let aperture_id = id.with("aperture");
    let mut selection = ui
        .data_mut(|data| data.get_temp::<String>(aperture_id))
        .filter(|selected| aperture_choices.iter().any(|(key, _)| *key == selected))
        .unwrap_or_else(|| "mounting_mask".into());
    let selector = handle.map(|handle| format!("{handle}:aperture"));
    choice(ui, "Aperture", aperture_id, &mut selection, &aperture_choices, selector.as_deref());
    let (opposite, paste, feature) = match selection.as_str() {
        "opposite_mask" => (true, false, &mut stack.opposite_mask),
        "mounting_paste" => (false, true, &mut stack.mounting_paste),
        "opposite_paste" => (true, true, &mut stack.opposite_paste),
        _ => (false, false, &mut stack.mounting_mask),
    };
    let scope = handle.map(|handle| format!("{handle}:opening:{selection}"));
    feature_fields(ui, aperture_id.with(&selection), ("Opening", scope.as_deref()), feature, default.clone(), unit, true);
    let opening_override = feature.clone();
    ui.data_mut(|data| data.insert_temp(aperture_id, selection));
    let mut comparison = original;
    comparison.adopt_legacy_stack();
    if comparison.pad_stack.as_deref().unwrap_or(&PadStack::default()) != &stack {
        pad.opposite_copper = None;
        pad.pad_stack = (stack != PadStack::default()).then(|| Box::new(stack));
    }
    if show_process {
        process_fields(ui, id.with("process"), pad, unit, inherited_process, handle);
    }
    let surface = if opposite { CopperSelector::Opposite } else { CopperSelector::Mounting };
    let effective_process = pad.process.unwrap_or_default().inherit(inherited_process.unwrap_or_default());
    let opening = if opening_override.is_some() {
        preview_feature(opening_override, default)
    } else if (paste && pad.copper == CopperBinding::AllCopper) || (opposite && pad.copper == CopperBinding::ComponentSide) {
        None
    } else if let Ok(Some(derived)) = effective_process.derived_aperture(pad, !opposite, paste) {
        derived
    } else {
        let copper = pad.pad_stack.as_deref().and_then(|s| s.copper.iter().find(|entry| entry.layer == surface).map(|entry| entry.feature.clone()));
        preview_feature(copper, default)
    };
    StackPreview { land, opening }
}

/// Edit per-pad solder-mask and solder-paste expansion margins and paste ratio, supporting
/// inherited "From rule" mode, explicit shared values (including 0 nm), and independent per-side
/// mounting/opposite overrides.
fn process_fields(ui: &mut Ui, id: Id, pad: &mut RectPad, unit: Unit, inherited: Option<Process>, handle: Option<&str>) {
    ui.separator();
    ui.label("Mask & paste expansion");
    let mut process = pad.process.unwrap_or_default();
    let allow_opposite = pad.copper == CopperBinding::AllCopper
        || pad.opposite_copper.is_some()
        || process.opposite_mask_margin_nm.is_some()
        || process.opposite_paste_margin_nm.is_some()
        || process.opposite_paste_ratio_ppm.is_some();

    let mask_mode = if process.mounting_mask_margin_nm.is_some() || process.opposite_mask_margin_nm.is_some() {
        "per_side"
    } else if process.mask_margin_nm.is_some() {
        "explicit"
    } else {
        "from_rule"
    };
    let mut selected_mask = mask_mode.to_owned();
    let mut mask_options = vec![("from_rule", "From rule".into()), ("explicit", "Explicit".into())];
    if allow_opposite || process.mounting_mask_margin_nm.is_some() {
        mask_options.push(("per_side", "Per side".into()));
    }
    choice(ui, "Mask expansion", id.with("mask_mode"), &mut selected_mask, &mask_options, handle.map(|h| format!("{h}:mask_mode")).as_deref());
    if selected_mask != mask_mode {
        match selected_mask.as_str() {
            "from_rule" => {
                process.mask_margin_nm = None;
                process.mounting_mask_margin_nm = None;
                process.opposite_mask_margin_nm = None;
            }
            "explicit" => {
                let seed = process.mounting_mask_margin_nm.or(process.opposite_mask_margin_nm).or(process.mask_margin_nm).unwrap_or(0);
                process.mask_margin_nm = Some(seed);
                process.mounting_mask_margin_nm = None;
                process.opposite_mask_margin_nm = None;
            }
            "per_side" => {
                let shared = process.mask_margin_nm;
                process.mounting_mask_margin_nm = process.mounting_mask_margin_nm.or(shared).or(Some(0));
                process.opposite_mask_margin_nm = process.opposite_mask_margin_nm.or(shared);
                process.mask_margin_nm = None;
            }
            _ => {}
        }
    }
    match selected_mask.as_str() {
        "from_rule" => {
            if let Some(inherited) = inherited {
                let effective = inherited.side_mask_margin_nm(true).unwrap_or(0);
                ui.label(format!("Rule mask: {} {}", pcbcraft_chrome::units::edit_label(i64::from(effective), unit), unit.symbol()));
            }
        }
        "explicit" => {
            if let Some(margin) = &mut process.mask_margin_nm {
                margin_i32(ui, "Mask margin", margin, unit, handle.map(|h| format!("{h}:mask_margin")).as_deref());
            }
        }
        "per_side" => {
            side_margin_fields(
                ui,
                id.with("mounting_mask"),
                "Mounting mask",
                &mut process.mounting_mask_margin_nm,
                unit,
                handle.map(|h| format!("{h}:mounting_mask")).as_deref(),
            );
            side_margin_fields(
                ui,
                id.with("opposite_mask"),
                "Opposite mask",
                &mut process.opposite_mask_margin_nm,
                unit,
                handle.map(|h| format!("{h}:opposite_mask")).as_deref(),
            );
        }
        _ => {}
    }

    let paste_mode = if process.mounting_paste_margin_nm.is_some()
        || process.opposite_paste_margin_nm.is_some()
        || process.mounting_paste_ratio_ppm.is_some()
        || process.opposite_paste_ratio_ppm.is_some()
    {
        "per_side"
    } else if process.paste_margin_nm.is_some() || process.paste_ratio_ppm.is_some() {
        "explicit"
    } else {
        "from_rule"
    };
    let mut selected_paste = paste_mode.to_owned();
    let mut paste_options = vec![("from_rule", "From rule".into()), ("explicit", "Explicit".into())];
    if allow_opposite || process.mounting_paste_margin_nm.is_some() || process.mounting_paste_ratio_ppm.is_some() {
        paste_options.push(("per_side", "Per side".into()));
    }
    choice(ui, "Paste expansion", id.with("paste_mode"), &mut selected_paste, &paste_options, handle.map(|h| format!("{h}:paste_mode")).as_deref());
    if selected_paste != paste_mode {
        match selected_paste.as_str() {
            "from_rule" => {
                process.paste_margin_nm = None;
                process.paste_ratio_ppm = None;
                process.mounting_paste_margin_nm = None;
                process.opposite_paste_margin_nm = None;
                process.mounting_paste_ratio_ppm = None;
                process.opposite_paste_ratio_ppm = None;
            }
            "explicit" => {
                let seed_margin = process.mounting_paste_margin_nm.or(process.opposite_paste_margin_nm).or(process.paste_margin_nm).unwrap_or(0);
                let seed_ratio = process.mounting_paste_ratio_ppm.or(process.opposite_paste_ratio_ppm).or(process.paste_ratio_ppm).unwrap_or(0);
                process.paste_margin_nm = Some(seed_margin);
                process.paste_ratio_ppm = Some(seed_ratio);
                process.mounting_paste_margin_nm = None;
                process.opposite_paste_margin_nm = None;
                process.mounting_paste_ratio_ppm = None;
                process.opposite_paste_ratio_ppm = None;
            }
            "per_side" => {
                let shared_margin = process.paste_margin_nm;
                let shared_ratio = process.paste_ratio_ppm;
                process.mounting_paste_margin_nm = process.mounting_paste_margin_nm.or(shared_margin).or(Some(0));
                process.mounting_paste_ratio_ppm = process.mounting_paste_ratio_ppm.or(shared_ratio).or(Some(0));
                process.opposite_paste_margin_nm = process.opposite_paste_margin_nm.or(shared_margin);
                process.opposite_paste_ratio_ppm = process.opposite_paste_ratio_ppm.or(shared_ratio);
                process.paste_margin_nm = None;
                process.paste_ratio_ppm = None;
            }
            _ => {}
        }
    }
    let inherited_rules = inherited.unwrap_or_default();
    match selected_paste.as_str() {
        "from_rule" => {
            if let Some(inherited) = inherited {
                let effective = inherited.side_paste_margin_nm(true).unwrap_or(0);
                let ratio_pct = f64::from(inherited.side_paste_ratio_ppm(true).unwrap_or(0)) / 10_000.0;
                ui.label(format!(
                    "Rule paste: {} {}, {:.2}%",
                    pcbcraft_chrome::units::edit_label(i64::from(effective), unit),
                    unit.symbol(),
                    ratio_pct
                ));
            }
        }
        "explicit" => {
            optional_margin_i32(
                ui,
                "Paste margin",
                &mut process.paste_margin_nm,
                inherited_rules.side_paste_margin_nm(true).unwrap_or(0),
                unit,
                handle.map(|h| format!("{h}:paste_margin")).as_deref(),
            );
            optional_ratio_ppm_field(
                ui,
                "Paste ratio",
                &mut process.paste_ratio_ppm,
                inherited_rules.side_paste_ratio_ppm(true).unwrap_or(0),
                handle.map(|h| format!("{h}:paste_ratio")).as_deref(),
            );
        }
        "per_side" => {
            side_paste_fields(
                ui,
                id.with("mounting_paste"),
                "Mounting paste",
                &mut process.mounting_paste_margin_nm,
                &mut process.mounting_paste_ratio_ppm,
                (inherited_rules.side_paste_margin_nm(true).unwrap_or(0), inherited_rules.side_paste_ratio_ppm(true).unwrap_or(0)),
                unit,
                handle.map(|h| format!("{h}:mounting_paste")).as_deref(),
            );
            side_paste_fields(
                ui,
                id.with("opposite_paste"),
                "Opposite paste",
                &mut process.opposite_paste_margin_nm,
                &mut process.opposite_paste_ratio_ppm,
                (inherited_rules.side_paste_margin_nm(false).unwrap_or(0), inherited_rules.side_paste_ratio_ppm(false).unwrap_or(0)),
                unit,
                handle.map(|h| format!("{h}:opposite_paste")).as_deref(),
            );
        }
        _ => {}
    }

    pad.process = (process != Process::default()).then_some(process);
}

/// Edit one face's optional solder-mask expansion: either inherited ("From rule") or an explicit margin.
fn side_margin_fields(ui: &mut Ui, id: Id, label: &str, value: &mut Option<i32>, unit: Unit, handle: Option<&str>) {
    let mode = if value.is_some() { "explicit" } else { "from_rule" };
    let mut selected = mode.to_owned();
    choice(
        ui,
        label,
        id.with("mode"),
        &mut selected,
        &[("from_rule", "From rule".into()), ("explicit", "Explicit".into())],
        handle.map(|h| format!("{h}:mode")).as_deref(),
    );
    if selected != mode {
        *value = (selected == "explicit").then_some(0);
    }
    if let Some(margin) = value {
        margin_i32(ui, &format!("{label} margin"), margin, unit, handle.map(|h| format!("{h}:margin")).as_deref());
    }
}

/// Edit one face's optional solder-paste margin and ratio: either inherited ("From rule") or explicit.
#[allow(clippy::too_many_arguments)]
fn side_paste_fields(
    ui: &mut Ui,
    id: Id,
    label: &str,
    margin: &mut Option<i32>,
    ratio: &mut Option<i32>,
    inherited: (i32, i32),
    unit: Unit,
    handle: Option<&str>,
) {
    let mode = if margin.is_some() || ratio.is_some() { "explicit" } else { "from_rule" };
    let mut selected = mode.to_owned();
    choice(
        ui,
        label,
        id.with("mode"),
        &mut selected,
        &[("from_rule", "From rule".into()), ("explicit", "Explicit".into())],
        handle.map(|h| format!("{h}:mode")).as_deref(),
    );
    if selected != mode {
        if selected == "explicit" {
            *margin = Some(0);
            *ratio = Some(0);
        } else {
            *margin = None;
            *ratio = None;
        }
    }
    if selected == "explicit" {
        optional_margin_i32(ui, &format!("{label} margin"), margin, inherited.0, unit, handle.map(|h| format!("{h}:margin")).as_deref());
        optional_ratio_ppm_field(ui, &format!("{label} ratio"), ratio, inherited.1, handle.map(|h| format!("{h}:ratio")).as_deref());
    }
}

/// Optional signed i32 margin editor that displays the actual inherited rule value when unset
/// (rather than a misleading 0 mm) and lets the user pin or override it explicitly.
fn optional_margin_i32(ui: &mut Ui, label: &str, value: &mut Option<i32>, inherited_nm: i32, unit: Unit, handle: Option<&str>) {
    if let Some(margin) = value {
        margin_i32(ui, label, margin, unit, handle);
    } else {
        let mut shown = inherited_nm;
        if margin_i32(ui, label, &mut shown, unit, handle) {
            *value = Some(shown);
        } else if ui.small_button(format!("Override {label} (from rule)")).clicked() {
            *value = Some(inherited_nm);
        }
    }
}

/// Signed i32 margin editor bounded to the native offset limit, returning true when edited.
fn margin_i32(ui: &mut Ui, label: &str, value: &mut i32, unit: Unit, handle: Option<&str>) -> bool {
    let limit = pcbcraft_engine::board::MAX_REFERENCE_OFFSET_NM;
    let mut wide = i64::from(*value);
    let response = length_in_range(ui, label, &mut wide, unit, -limit..=limit);
    if let Some(handle) = handle {
        automation::publish(ui, &response, handle);
    }
    if response.changed() {
        *value = wide.clamp(-limit, limit) as i32;
        return true;
    }
    false
}

/// Percentage paste-ratio editor that displays the actual inherited rule ratio when unset
/// (rather than a misleading 0%) and lets the user pin or override it explicitly.
fn optional_ratio_ppm_field(ui: &mut Ui, label: &str, value: &mut Option<i32>, inherited_ppm: i32, handle: Option<&str>) {
    let mut pct = f64::from(value.unwrap_or(inherited_ppm)) / 10_000.0;
    let response = properties::field(ui, label, |ui| ui.add(egui::DragValue::new(&mut pct).range(-100.0..=100.0).speed(0.5).suffix("%")));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, response.enabled(), label));
    if let Some(handle) = handle {
        automation::publish(ui, &response, handle);
    }
    if response.changed() {
        *value = Some((pct * 10_000.0).round().clamp(-1_000_000.0, 1_000_000.0) as i32);
    } else if value.is_none() && ui.small_button(format!("Override {label} (from rule)")).clicked() {
        *value = Some(inherited_ppm);
    }
}

/// Show inherited geometry and explicit omissions with the same rules as fabrication.
fn preview_feature(value: Option<LayerFeature>, default: OffsetLand) -> Option<OffsetLand> {
    match value {
        None => Some(default),
        Some(LayerFeature::Shape { land }) => Some(land),
        Some(LayerFeature::Omitted) => None,
    }
}

/// Edit one override without changing the authored default geometry.
fn feature_fields(ui: &mut Ui, id: Id, field: (&str, Option<&str>), value: &mut Option<LayerFeature>, default: OffsetLand, unit: Unit, omit: bool) {
    let (label, handle) = field;
    let mode = match value {
        None => "inherit",
        Some(LayerFeature::Omitted) => "omit",
        Some(LayerFeature::Shape { .. }) => "custom",
    };
    let mut selection = mode.to_owned();
    let mut options = vec![("inherit", "Inherit".into()), ("custom", "Custom".into())];
    if omit {
        options.push(("omit", "Omit".into()));
    }
    let mode_handle = handle.map(|handle| format!("{handle}:mode"));
    choice(ui, label, id, &mut selection, &options, mode_handle.as_deref());
    if selection != mode {
        *value = match selection.as_str() {
            "omit" => Some(LayerFeature::Omitted),
            "custom" => Some(LayerFeature::Shape { land: default }),
            _ => None,
        };
    }
    if let Some(LayerFeature::Shape { land }) = value {
        land_fields(ui, id, land, unit, true, handle);
    }
}

/// Edit physical dimensions and orientation, retaining exact nanometers until a field changes.
fn land_fields(ui: &mut Ui, id: Id, land: &mut OffsetLand, unit: Unit, offset: bool, handle: Option<&str>) {
    let shape = match land.geometry.shape {
        PadShape::Rectangle => "rect",
        PadShape::RoundedRectangle => "rounded",
        PadShape::Circle => "circle",
        PadShape::Oval => "oval",
        PadShape::Polygon { .. } => "polygon",
        PadShape::Compound { .. } => "compound",
        PadShape::ChamferedRectangle { .. } => "chamfered",
        PadShape::Trapezoid { .. } => "trapezoid",
    };
    if land.geometry.shape.is_polygon() || land.geometry.shape.uses_analytic_material() {
        ui.label(match shape {
            "polygon" => "Polygon",
            "compound" => "Compound",
            "chamfered" => "Chamfered rectangle",
            _ => "Trapezoid",
        });
    } else {
        let mut selected = shape.to_owned();
        let shape_handle = handle.map(|handle| format!("{handle}:shape"));
        choice(
            ui,
            "Shape",
            id.with("shape"),
            &mut selected,
            &[("rect", "Rectangle".into()), ("rounded", "Rounded rectangle".into()), ("circle", "Circle".into()), ("oval", "Obround".into())],
            shape_handle.as_deref(),
        );
        if selected != shape {
            land.geometry.shape = match selected.as_str() {
                "rounded" => PadShape::RoundedRectangle,
                "circle" => PadShape::Circle,
                "oval" => PadShape::Oval,
                _ => PadShape::Rectangle,
            };
            land.geometry.corner_radius_nm =
                if land.geometry.shape == PadShape::RoundedRectangle { (land.geometry.width_nm.min(land.geometry.height_nm) / 4).max(1) } else { 0 };
        }
        length(ui, "Width", &mut land.geometry.width_nm, unit, false, handle.map(|handle| format!("{handle}:width")).as_deref());
        if land.geometry.shape == PadShape::Circle {
            land.geometry.height_nm = land.geometry.width_nm;
        } else {
            length(ui, "Height", &mut land.geometry.height_nm, unit, false, handle.map(|handle| format!("{handle}:height")).as_deref());
        }
        if land.geometry.shape == PadShape::RoundedRectangle {
            length(
                ui,
                "Corner radius",
                &mut land.geometry.corner_radius_nm,
                unit,
                false,
                handle.map(|handle| format!("{handle}:corner_radius")).as_deref(),
            );
        }
    }
    let angle = properties::field(ui, "Angle", |ui| ui.add(egui::DragValue::new(&mut land.geometry.rotation).range(0..=359).suffix("°")));
    if let Some(handle) = handle {
        automation::publish(ui, &angle, format!("{handle}:angle"));
    }
    if offset {
        length(ui, "Offset X", &mut land.offset.x_nm, unit, true, handle.map(|handle| format!("{handle}:offset_x")).as_deref());
        length(ui, "Offset Y", &mut land.offset.y_nm, unit, true, handle.map(|handle| format!("{handle}:offset_y")).as_deref());
    }
}

/// Convert a displayed length only on an explicit edit.
fn length(ui: &mut Ui, label: &str, value: &mut i64, unit: Unit, signed: bool, handle: Option<&str>) {
    let limit = pcbcraft_engine::board::MAX_REFERENCE_OFFSET_NM;
    let min = if signed { -limit } else { 1 };
    let response = length_in_range(ui, label, value, unit, min..=limit);
    if let Some(handle) = handle {
        automation::publish(ui, &response, handle);
    }
}

fn choice(ui: &mut Ui, label: &str, id: Id, value: &mut String, options: &[(&str, String)], handle: Option<&str>) {
    if let Some(handle) = handle {
        properties::named_choice(ui, label, id, value, options, handle);
    } else {
        properties::choice(ui, label, id, value, options);
    }
}

/// Use the shared property row and convert displayed lengths only after an edit.
pub(super) fn length_in_range(ui: &mut Ui, label: &str, value: &mut i64, unit: Unit, range: std::ops::RangeInclusive<i64>) -> egui::Response {
    let scale = unit.nm_per_unit() as f64;
    let mut shown = *value as f64 / scale;
    let range = *range.start() as f64 / scale..=*range.end() as f64 / scale;
    let response =
        properties::field(ui, label, |ui| ui.add(egui::DragValue::new(&mut shown).range(range).speed(0.01).suffix(format!(" {}", unit.symbol()))));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, response.enabled(), label));
    if response.changed() {
        *value = (shown * scale).round() as i64;
    }
    response
}
