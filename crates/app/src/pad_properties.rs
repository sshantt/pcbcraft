//! Shared pad-stack fields for reusable footprints and placed-pad overrides.

use egui::{Id, Ui};
use pcbcraft_chrome::{automation, controls, properties, units::Unit};
use pcbcraft_engine::{
    board::{
        definition::{CopperBinding, PadShape, RectPad},
        padstack::{CopperOverride, CopperSelector, LandGeometry, LayerFeature, MAX_MASK_OPENINGS, MAX_PASTE_OPENINGS, OffsetLand, PadStack},
        setup::Stratum,
        view::BoardView,
    },
    schematic::Point,
};
use serde_json::{Value, json};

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
    let id = ui.make_persistent_id(("pad-properties", board.target.board, footprint, number));
    let mut draft = ui
        .data_mut(|data| data.get_temp::<(u64, RectPad)>(id))
        .filter(|(captured, _)| *captured == revision)
        .map_or_else(|| auth.effective.clone(), |(_, pad)| pad);
    let placement = board.footprint(footprint)?;
    let layers = layer_choices(board, placement.bottom);
    let mut action = None;
    properties::identity(ui, "Pad Properties", &format!("{} · Pad {number}", placement.reference));
    ui.label(if auth.overridden { "Board override" } else { "Footprint default" });
    ui.add_enabled_ui(enabled && !auth.locked, |ui| {
        egui::ScrollArea::vertical().id_salt(id).max_height(440.).show(ui, |ui| {
            default_fields(ui, id, &mut draft, unit, &handle);
            stack_fields(ui, id.with("stack"), &mut draft, unit, Some(&layers), Some(&handle));
        });
        ui.horizontal_wrapped(|ui| {
            let apply = ui.add_enabled_ui(draft != *auth.effective, |ui| controls::button(ui, "Apply")).inner;
            automation::publish(ui, &apply, format!("{handle}:apply"));
            if apply.clicked() {
                action = Some(json!({"footprint":footprint,"pad":number,"properties":draft}));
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
    pub(super) openings: Vec<OffsetLand>,
}

/// Edit layer overrides using either the placed board's named layers or reusable selectors.
pub(super) fn stack_fields(
    ui: &mut Ui,
    id: Id,
    pad: &mut RectPad,
    unit: Unit,
    board_layers: Option<&[(CopperSelector, String)]>,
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
    let (opposite, paste, max_openings) = match selection.as_str() {
        "opposite_mask" => (true, false, MAX_MASK_OPENINGS),
        "mounting_paste" => (false, true, MAX_PASTE_OPENINGS),
        "opposite_paste" => (true, true, MAX_PASTE_OPENINGS),
        _ => (false, false, MAX_MASK_OPENINGS),
    };
    let surface = if opposite { CopperSelector::Opposite } else { CopperSelector::Mounting };
    let copper = stack.copper.iter().find(|entry| entry.layer == surface).map(|entry| entry.feature.clone());
    let seed_reference = preview_feature(copper.clone(), default.clone()).unwrap_or_else(|| default.clone());
    let (feature, openings) = match selection.as_str() {
        "opposite_mask" => (&mut stack.opposite_mask, &mut stack.opposite_mask_openings),
        "mounting_paste" => (&mut stack.mounting_paste, &mut stack.mounting_paste_openings),
        "opposite_paste" => (&mut stack.opposite_paste, &mut stack.opposite_paste_openings),
        _ => (&mut stack.mounting_mask, &mut stack.mounting_mask_openings),
    };
    let allow_multiple = !paste || !opposite || pad.copper == CopperBinding::AllCopper || !openings.is_empty();
    let scope = handle.map(|handle| format!("{handle}:opening:{selection}"));
    aperture_fields(
        ui,
        aperture_id.with(&selection),
        ("Opening", scope.as_deref()),
        feature,
        openings,
        default.clone(),
        &seed_reference,
        unit,
        allow_multiple,
        max_openings,
    );
    let preview_openings = if !openings.is_empty() {
        openings.clone()
    } else if feature.is_some() {
        preview_feature(feature.clone(), default).into_iter().collect()
    } else if (paste && pad.copper == CopperBinding::AllCopper) || (opposite && pad.copper == CopperBinding::ComponentSide) {
        Vec::new()
    } else {
        preview_feature(copper, default).into_iter().collect()
    };
    ui.data_mut(|data| data.insert_temp(aperture_id, selection));
    let mut comparison = original;
    comparison.adopt_legacy_stack();
    if comparison.pad_stack.as_deref().unwrap_or(&PadStack::default()) != &stack {
        pad.opposite_copper = None;
        pad.pad_stack = (stack != PadStack::default()).then(|| Box::new(stack));
    }
    StackPreview { land, openings: preview_openings }
}

/// Show inherited geometry and explicit omissions with the same rules as fabrication.
fn preview_feature(value: Option<LayerFeature>, default: OffsetLand) -> Option<OffsetLand> {
    match value {
        None => Some(default),
        Some(LayerFeature::Shape { land }) => Some(land),
        Some(LayerFeature::Omitted) => None,
    }
}

/// Edit one process aperture face: inherit from copper, author a single shape, author a list of
/// 2 to `max_openings` separate openings, or omit the opening completely.
#[allow(clippy::too_many_arguments)]
fn aperture_fields(
    ui: &mut Ui,
    id: Id,
    field: (&str, Option<&str>),
    feature: &mut Option<LayerFeature>,
    openings: &mut Vec<OffsetLand>,
    default: OffsetLand,
    seed_reference: &OffsetLand,
    unit: Unit,
    allow_multiple: bool,
    max_openings: usize,
) {
    let (label, handle) = field;
    let mode = if !openings.is_empty() {
        "multiple"
    } else {
        match feature {
            None => "inherit",
            Some(LayerFeature::Omitted) => "omit",
            Some(LayerFeature::Shape { .. }) => "custom",
        }
    };
    let mut selection = mode.to_owned();
    let mut options = vec![("inherit", "Inherit".into()), ("custom", "Custom".into())];
    if allow_multiple {
        options.push(("multiple", "Multiple openings".into()));
    }
    options.push(("omit", "Omit".into()));
    let mode_handle = handle.map(|handle| format!("{handle}:mode"));
    choice(ui, label, id, &mut selection, &options, mode_handle.as_deref());
    if selection != mode {
        match selection.as_str() {
            "omit" => {
                openings.clear();
                *feature = Some(LayerFeature::Omitted);
            }
            "custom" => {
                let land = openings.first().cloned().unwrap_or(default);
                openings.clear();
                *feature = Some(LayerFeature::Shape { land });
            }
            "multiple" => {
                *feature = None;
                if openings.len() < 2 {
                    *openings = seed_openings(seed_reference);
                }
            }
            _ => {
                openings.clear();
                *feature = None;
            }
        }
    }
    if let Some(LayerFeature::Shape { land }) = feature {
        land_fields(ui, id, land, unit, true, handle);
    } else if !openings.is_empty() {
        let add_handle = handle.map(|handle| format!("{handle}:add"));
        if action_button(ui, openings.len() < max_openings, "Add opening", add_handle.as_deref()).clicked() {
            openings.push(next_opening(openings));
        }
        let mut remove = None;
        let count = openings.len();
        for (index, opening) in openings.iter_mut().enumerate() {
            let item_handle = handle.map(|handle| format!("{handle}:item:{index}"));
            let title = format!("Opening {}", index + 1);
            let body = |ui: &mut Ui| {
                land_fields(ui, id.with(("opening", index)), opening, unit, true, item_handle.as_deref());
                let remove_handle = item_handle.as_ref().map(|item| format!("{item}:remove"));
                if action_button(ui, count > 2, "Remove opening", remove_handle.as_deref()).clicked() {
                    remove = Some(index);
                }
            };
            if let Some(item_handle) = &item_handle {
                controls::named_collapsing(ui, id.with(("item", index)), &title, index == 0, None, item_handle.clone(), body);
            } else {
                controls::collapsing(ui, id.with(("item", index)), &title, index == 0, None, body);
            }
        }
        if let Some(index) = remove {
            openings.remove(index);
        }
    }
}

/// Seed two valid, non-overlapping rectangular openings centered within a reference land so
/// switching to multiple openings starts in a valid state.
fn seed_openings(reference: &OffsetLand) -> Vec<OffsetLand> {
    let (w, h, cx, cy) = match &reference.geometry.shape {
        PadShape::Polygon { points, .. } if !points.is_empty() => {
            let (min_x, max_x) = points.iter().fold((i64::MAX, i64::MIN), |(lo, hi), p| (lo.min(p.x_nm), hi.max(p.x_nm)));
            let (min_y, max_y) = points.iter().fold((i64::MAX, i64::MIN), |(lo, hi), p| (lo.min(p.y_nm), hi.max(p.y_nm)));
            ((max_x - min_x).max(1), (max_y - min_y).max(1), (min_x + max_x) / 2, (min_y + max_y) / 2)
        }
        _ => (reference.geometry.width_nm.max(1), reference.geometry.height_nm.max(1), 0, 0),
    };
    let rotation = reference.geometry.rotation;
    let (win_w, win_h, dx, dy) = if w >= h {
        let win_w = (w / 3).max(1);
        let win_h = (h / 2).max(1);
        let dx = (w / 4).max(win_w / 2 + 1);
        (win_w, win_h, dx, 0)
    } else {
        let win_w = (w / 2).max(1);
        let win_h = (h / 3).max(1);
        let dy = (h / 4).max(win_h / 2 + 1);
        (win_w, win_h, 0, dy)
    };
    let limit = pcbcraft_engine::board::MAX_REFERENCE_OFFSET_NM;
    let place = |sx: i64, sy: i64| {
        let (rx, ry) = pcbcraft_engine::board::rotate(cx.saturating_add(sx), cy.saturating_add(sy), rotation);
        OffsetLand {
            geometry: LandGeometry { width_nm: win_w, height_nm: win_h, rotation, shape: PadShape::Rectangle, corner_radius_nm: 0 },
            offset: Point {
                x_nm: reference.offset.x_nm.saturating_add(rx).clamp(-limit, limit),
                y_nm: reference.offset.y_nm.saturating_add(ry).clamp(-limit, limit),
            },
        }
    };
    vec![place(-dx, -dy), place(dx, dy)]
}

/// Clone the last opening shifted along its local X axis so newly added entries do not overlap.
fn next_opening(openings: &[OffsetLand]) -> OffsetLand {
    let limit = pcbcraft_engine::board::MAX_REFERENCE_OFFSET_NM;
    let mut added = openings.last().cloned().unwrap_or(OffsetLand {
        geometry: LandGeometry { width_nm: 200_000, height_nm: 200_000, rotation: 0, shape: PadShape::Rectangle, corner_radius_nm: 0 },
        offset: Point { x_nm: 0, y_nm: 0 },
    });
    let step = added.geometry.width_nm.saturating_add((added.geometry.width_nm / 4).max(1));
    let (dx, dy) = pcbcraft_engine::board::rotate(step, 0, added.geometry.rotation);
    let candidate = Point { x_nm: added.offset.x_nm.saturating_add(dx), y_nm: added.offset.y_nm.saturating_add(dy) };
    if candidate.x_nm.abs() <= limit && candidate.y_nm.abs() <= limit {
        added.offset = candidate;
    } else {
        added.offset = Point {
            x_nm: added.offset.x_nm.saturating_sub(dx).clamp(-limit, limit),
            y_nm: added.offset.y_nm.saturating_sub(dy).clamp(-limit, limit),
        };
    }
    added
}

/// Render an enabled/disabled action button with an optional live automation handle.
fn action_button(ui: &mut Ui, enabled: bool, label: &str, handle: Option<&str>) -> egui::Response {
    if let Some(handle) = handle {
        controls::named_button(ui, enabled, label, handle)
    } else {
        controls::enabled_button(ui, enabled, label)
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
