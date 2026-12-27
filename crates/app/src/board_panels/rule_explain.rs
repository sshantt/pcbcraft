//! Read-only "Design rules" explanation section inside the Board Properties inspector.
//!
//! Executes the exact same `rules.explain` engine command exposed over MCP, cached per
//! `(revision, board, object, mode)`, so Properties and MCP never diverge.
use crate::editor_view::ViewId;
use egui::Ui;
use pcbcraft_chrome::{automation, shell, units};
use pcbcraft_engine::{
    Session,
    design_rules::{self, Mode},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheKey {
    revision: u64,
    board: Uuid,
    object: String,
    mode: Mode,
}

#[derive(Clone, Debug)]
struct CacheEntry {
    key: CacheKey,
    response: Result<Value, String>,
}

/// View-local UI state and revision-keyed cache for `rules.explain` in Board Properties.
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) open: bool,
    pub(crate) mode: Mode,
    expanded_kinds: BTreeSet<String>,
    cache: Option<CacheEntry>,
    #[cfg(test)]
    pub(crate) lookups: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: true,
            mode: Mode::Live,
            expanded_kinds: BTreeSet::new(),
            cache: None,
            #[cfg(test)]
            lookups: 0,
        }
    }
}

impl State {
    /// The last cached `rules.explain` JSON payload for this view, for parity tests.
    #[cfg(test)]
    pub(crate) fn cached_response(&self) -> Option<&Value> {
        self.cache.as_ref().and_then(|entry| entry.response.as_ref().ok())
    }

    /// Ensure the cache holds the current `rules.explain` response for `(revision, board, object, mode)`.
    fn ensure_loaded(&mut self, session: &mut Session, board: Uuid, object: &str, revision: u64) {
        let key = CacheKey { revision, board, object: object.to_owned(), mode: self.mode };
        if self.cache.as_ref().is_some_and(|entry| entry.key == key) {
            return;
        }
        let params = json!({"board": board, "object": object, "mode": self.mode.as_str()});
        let response = session.execute(design_rules::EXPLAIN, &params).map_err(|error| error.to_string());
        self.cache = Some(CacheEntry { key, response });
        #[cfg(test)]
        {
            self.lookups += 1;
        }
    }

    /// Render the collapsible, read-only Design rules explanation for one selected copper object.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        session: &mut Session,
        board: Uuid,
        object: &str,
        unit: units::Unit,
        view: ViewId,
        revision: u64,
    ) {
        let scope = format!("properties:{}:design_rules", view.0);
        ui.horizontal_wrapped(|ui| {
            let toggle_label = if self.open { "▾ Design rules" } else { "▸ Design rules" };
            let toggle = ui.selectable_label(self.open, toggle_label);
            automation::publish(ui, &toggle, scope.clone());
            if toggle.clicked() {
                self.open = !self.open;
            }
            if self.open {
                for (mode, label) in [(Mode::Live, "Live"), (Mode::Full, "Full")] {
                    let button = ui.selectable_label(self.mode == mode, label);
                    automation::publish(ui, &button, format!("{scope}:mode:{}", mode.as_str()));
                    if button.clicked() && self.mode != mode {
                        self.mode = mode;
                    }
                }
            }
        });
        if !self.open {
            return;
        }

        self.ensure_loaded(session, board, object, revision);
        let Some(entry) = &self.cache else {
            return;
        };
        let value = match &entry.response {
            Ok(value) => value.clone(),
            Err(message) => {
                ui.add(egui::Label::new(shell::error(format!("Rules unavailable: {message}"))).wrap());
                return;
            }
        };

        let kinds = value["kinds"].as_array().map(Vec::as_slice).unwrap_or_default();
        let relevant: Vec<&Value> = kinds
            .iter()
            .filter(|kind| {
                kind["status"].as_str() != Some("no_rule")
                    || kind["entries"].as_array().is_some_and(|entries| !entries.is_empty())
                    || kind["conflicts"].as_array().is_some_and(|conflicts| !conflicts.is_empty())
            })
            .collect();
        let excluded_pairs = value["class_pair_rules_excluded"].as_u64().unwrap_or(0);

        if relevant.is_empty() {
            ui.add(egui::Label::new(shell::dim(format!("No scoped design rules apply in {} mode.", self.mode.as_str()))).wrap());
            if excluded_pairs > 0 {
                ui.add(egui::Label::new(shell::dim(format!("{excluded_pairs} pairwise class-pair rule(s) excluded (single-object view)."))).wrap());
            }
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt(("design_rule_explain", view.0, object))
            .max_height(240.0)
            .show(ui, |ui| {
                for kind in relevant {
                    let Some(kind_id) = kind["kind"].as_str() else {
                        continue;
                    };
                    let status = kind["status"].as_str().unwrap_or("no_rule");
                    let combining = kind["combining"].as_bool().unwrap_or(false);
                    let effective = kind["effective_value_nm"].as_i64();
                    let active_rules = kind["active_rules"].as_array().map(Vec::as_slice).unwrap_or_default();
                    let entries = kind["entries"].as_array().map(Vec::as_slice).unwrap_or_default();
                    let warnings = kind["warnings"].as_array().map(Vec::as_slice).unwrap_or_default();
                    let conflicts = kind["conflicts"].as_array().map(Vec::as_slice).unwrap_or_default();

                    let expanded = status == "conflict" || self.expanded_kinds.contains(kind_id);
                    let value_summary = match (status, effective) {
                        ("resolved", Some(nm)) => {
                            let formatted = units::label(nm, unit);
                            if combining { format!("{formatted} (combined)") } else { formatted }
                        }
                        ("conflict", _) => "Conflict".to_owned(),
                        _ => "No active rule".to_owned(),
                    };
                    let marker = if expanded { "▾" } else { "▸" };
                    let row_text = format!("{marker} {}: {value_summary}", kind_label(kind_id));
                    let row_response = ui.selectable_label(expanded, row_text);
                    automation::publish(ui, &row_response, format!("{scope}:kind:{kind_id}"));
                    if row_response.clicked() && status != "conflict" {
                        if self.expanded_kinds.contains(kind_id) {
                            self.expanded_kinds.remove(kind_id);
                        } else {
                            self.expanded_kinds.insert(kind_id.to_owned());
                        }
                    }

                    if !active_rules.is_empty() {
                        let summary = active_rules
                            .iter()
                            .map(|rule| format!("{} ({})", rule["name"].as_str().unwrap_or("Rule"), format_source(&rule["source"])))
                            .collect::<Vec<_>>()
                            .join(", ");
                        ui.add(egui::Label::new(shell::dim(format!("Active: {summary}"))).wrap());
                    }
                    for warning in warnings {
                        if let Some(message) = warning["message"].as_str() {
                            ui.add(egui::Label::new(shell::dim(format!("Warning: {message}"))).wrap());
                        }
                    }
                    for conflict in conflicts {
                        if let Some(message) = conflict["message"].as_str() {
                            ui.add(egui::Label::new(shell::error(format!("Conflict: {message}"))).wrap());
                        }
                    }

                    if expanded {
                        ui.indent(format!("rule_explain_entries_{kind_id}"), |ui| {
                            for entry in entries {
                                let name = entry["name"].as_str().unwrap_or("Rule");
                                let value_nm = entry["value_nm"].as_i64().unwrap_or(0);
                                let outcome = entry["outcome"].as_str().unwrap_or("rejected");
                                let entry_status = entry["status"].as_str().unwrap_or("rejected");
                                let level = entry["level"].as_str().unwrap_or("");
                                let priority = entry["priority"].as_u64().unwrap_or(0);
                                let source = format_source(&entry["source"]);
                                let outranked = entry["outranked_by"].as_str().map(|axis| format!(" by {axis}")).unwrap_or_default();
                                let header = format!(
                                    "{name} — {} [{outcome} · {entry_status}{outranked}] ({level}, p{priority}, {source})",
                                    units::label(value_nm, unit)
                                );
                                if entry_status == "conflicting" {
                                    ui.add(egui::Label::new(shell::error(header)).wrap());
                                } else {
                                    ui.add(egui::Label::new(header).wrap());
                                }
                                if let Some(reason) = entry["reason"].as_str() {
                                    ui.add(egui::Label::new(shell::dim(reason)).wrap());
                                }
                            }
                        });
                    }
                    ui.add_space(4.0);
                }
                if excluded_pairs > 0 {
                    ui.add(egui::Label::new(shell::dim(format!("{excluded_pairs} pairwise class-pair rule(s) excluded (single-object view)."))).wrap());
                }
            });
    }
}

fn format_source(source: &Value) -> String {
    match source["kind"].as_str() {
        Some("rule_set") => {
            let name = source["name"].as_str().unwrap_or("Rule set");
            let rev = source["revision"].as_u64().unwrap_or(1);
            format!("set: {name} r{rev}")
        }
        _ => "inline".to_owned(),
    }
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "clearance_nm" => "Clearance",
        "min_track_width_nm" => "Min track width",
        "edge_clearance_nm" => "Edge clearance",
        "min_annular_ring_nm" => "Min annular ring",
        "min_via_diameter_nm" => "Min via diameter",
        "max_via_diameter_nm" => "Max via diameter",
        "min_via_drill_nm" => "Min via drill",
        "max_via_drill_nm" => "Max via drill",
        "preferred_track_width_nm" => "Preferred track width",
        "preferred_via_diameter_nm" => "Preferred via diameter",
        "preferred_via_drill_nm" => "Preferred via drill",
        other => other,
    }
}
