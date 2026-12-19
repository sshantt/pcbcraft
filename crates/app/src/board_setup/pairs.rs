//! Front/back layer pairs staged with the layer catalog and published by the same Apply.
use super::*;
use pcbcraft_chrome::automation;
use pcbcraft_engine::board::setup::{LayerPair, PairRole};
use uuid::Uuid;

/// The pair being composed before it joins the draft.
#[derive(Debug)]
pub(super) struct Draft {
    role: PairRole,
    top: Option<Uuid>,
    bottom: Option<Uuid>,
}

impl Default for Draft {
    fn default() -> Self {
        Self { role: PairRole::Silkscreen, top: None, bottom: None }
    }
}

/// Presentation names; command inputs keep the saved role tokens.
pub(super) fn role_name(role: PairRole) -> &'static str {
    match role {
        PairRole::Assembly => "Assembly drawing",
        PairRole::Body3d => "3D body outline",
        PairRole::Courtyard => "Courtyard",
        PairRole::Fabrication => "Fabrication",
        PairRole::Silkscreen => "Silkscreen",
        PairRole::Mask => "Solder mask",
        PairRole::Paste => "Solder paste",
        PairRole::Adhesive => "Adhesive",
        PairRole::Mechanical => "Mechanical",
    }
}

/// One layer choice over the layers that can stand on this side of a pair of the role.
fn layer_choice(ui: &mut Ui, label: &str, handle: &str, value: &mut Option<Uuid>, layers: &[(Uuid, &str)]) {
    form::field(ui, label, |ui| {
        let selected = value.and_then(|id| layers.iter().find(|(layer_id, _)| *layer_id == id)).map_or("Choose a layer", |(_, name)| *name);
        let trigger = pcbcraft_chrome::controls::Choice::from_id_salt(handle)
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for &(id, name) in layers {
                    let option = ui.selectable_value(value, Some(id), name);
                    automation::publish(ui, &option, format!("{handle}:{id}"));
                }
            })
            .response;
        trigger.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, label));
        automation::publish(ui, &trigger, handle);
    });
}

impl Candidate {
    /// The draft's pairs whose two layers are still in use.
    pub(super) fn kept_pairs(&self) -> Vec<LayerPair> {
        let used = |id: Uuid| self.setup.layers().iter().position(|layer| layer.id == id).is_some_and(|index| self.enabled[index]);
        self.pairs.iter().filter(|pair| used(pair.top) && used(pair.bottom)).cloned().collect()
    }
}

impl Edit {
    /// List the staged pairs with a Remove button each, and compose a new pair from layers in use
    /// that suit its role and are not yet paired. Shared setup validation checks every addition.
    pub(super) fn pairs(&mut self, ui: &mut Ui) {
        properties::section(ui, "Top/bottom pairs");
        let candidate = &mut self.candidate;
        let name = |id: Uuid| {
            candidate
                .setup
                .layers()
                .iter()
                .position(|layer| layer.id == id)
                .and_then(|index| candidate.names.get(index))
                .cloned()
                .unwrap_or_else(|| id.to_string())
        };
        let mut removed = None;
        form::card(ui, |ui| {
            let pairs = candidate.kept_pairs();
            if pairs.is_empty() {
                ui.label("No layers are paired. A pair tells which back layer mirrors a front layer when a part moves to the other side.");
            }
            egui::Grid::new("board_setup_pairs").num_columns(4).show(ui, |ui| {
                for pair in &pairs {
                    ui.label(role_name(pair.role));
                    ui.label(name(pair.top));
                    ui.label(name(pair.bottom));
                    let remove = pcbcraft_chrome::controls::button(ui, "Remove");
                    remove.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Remove {} pair", role_name(pair.role))));
                    automation::publish(ui, &remove, format!("board_setup:pairs:{}:remove", pair.top));
                    if remove.clicked() {
                        removed = Some(pair.top);
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(top) = removed {
            candidate.pairs.retain(|pair| pair.top != top);
        }
        let paired: BTreeSet<Uuid> = candidate.kept_pairs().iter().flat_map(|pair| [pair.top, pair.bottom]).collect();
        let draft = &mut self.new_pair;
        let mut added = None;
        form::card(ui, |ui| {
            form::field(ui, "Role", |ui| {
                let trigger = pcbcraft_chrome::controls::Choice::from_id_salt("board_setup_pair_role")
                    .selected_text(role_name(draft.role))
                    .show_ui(ui, |ui| {
                        for role in PairRole::all() {
                            let option = ui.selectable_value(&mut draft.role, role, role_name(role));
                            automation::publish(ui, &option, format!("board_setup:pairs:new:role:{role}"));
                        }
                    })
                    .response;
                trigger.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Pair role"));
                automation::publish(ui, &trigger, "board_setup:pairs:new:role");
            });
            let (setup, names, enabled, paired, role) = (&candidate.setup, &candidate.names, &candidate.enabled, &paired, draft.role);
            let side_layers = move |side: Side| {
                setup
                    .layers()
                    .iter()
                    .enumerate()
                    .filter(|(index, layer)| enabled[*index] && !paired.contains(&layer.id) && role.accepts(layer) && layer.side != Some(side))
                    .map(|(index, layer)| (layer.id, names.get(index).map_or(layer.name.as_str(), String::as_str)))
                    .collect::<Vec<_>>()
            };
            let (fronts, backs) = (side_layers(Side::Back), side_layers(Side::Front));
            if draft.top.is_some_and(|id| !fronts.iter().any(|(layer_id, _)| *layer_id == id)) {
                draft.top = None;
            }
            if draft.bottom.is_some_and(|id| !backs.iter().any(|(layer_id, _)| *layer_id == id)) {
                draft.bottom = None;
            }
            layer_choice(ui, "Top layer", "board_setup:pairs:new:top", &mut draft.top, &fronts);
            layer_choice(ui, "Bottom layer", "board_setup:pairs:new:bottom", &mut draft.bottom, &backs);
            let add = pcbcraft_chrome::controls::button(ui, "Add pair");
            automation::publish(ui, &add, "board_setup:pairs:new:add");
            if add.clicked() {
                added = Some(match (draft.top, draft.bottom) {
                    (Some(top), Some(bottom)) => Ok(LayerPair { role: draft.role, top, bottom }),
                    _ => Err("Choose a top and a bottom layer for the pair.".to_owned()),
                });
            }
        });
        if let Some(pair) = added {
            let mut pairs = self.candidate.kept_pairs();
            let result = pair.and_then(|pair| {
                pairs.push(pair);
                self.candidate.value(self.unit)?.with_layer_pairs(pairs.clone()).map_err(|error| error.to_string())
            });
            match result {
                Ok(setup) => {
                    self.candidate.pairs = setup.layer_pairs().to_vec();
                    self.new_pair = Draft::default();
                    self.error = None;
                }
                Err(error) => self.error = Some(error),
            }
        }
    }
}
