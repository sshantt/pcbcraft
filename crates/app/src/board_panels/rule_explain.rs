//! Read-only "Design rules" explanation section inside the Board Properties inspector.
//!
//! Executes the exact same `rules.explain` engine command exposed over MCP, cached per
//! `(revision, board, object, mode)`, so Properties and MCP never diverge. Snapshot-bound board
//! net authority and authored copper memberships are prepared cooperatively under a shared
//! per-frame unit budget into the snapshot's revision-keyed cache, so selection and mode changes
//! reuse prepared authority without synchronous full-board island, graph, or terminal-index rebuilds.
use crate::editor_view::ViewId;
use egui::Ui;
use pcbcraft_chrome::{automation, shell, units};
use pcbcraft_engine::{
    Session,
    board::track::AuthoredCopperPrep,
    design_rules::{self, ExplainPrepKind, Mode},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Maximum cooperative preparation units advanced per render frame while warming snapshot-bound
/// board net authority and authored copper memberships. Every phase (cooperative baseline terminal
/// indexing, `GraphBuilder` identity-graph/intent/target authority, footprint projection and
/// pad-artwork/material validation, contour/arc/index setup, net-tie projection, contact walks,
/// root grouping and membership mapping) debits from this single shared budget.
const COPPER_PREP_BUDGET: usize = 2048;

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

enum LoadState {
    Ready,
    Pending,
}

/// View-local UI state and revision-keyed cache for `rules.explain` in Board Properties.
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) open: bool,
    pub(crate) mode: Mode,
    expanded_kinds: BTreeSet<String>,
    cache: Option<CacheEntry>,
    prep: Option<(u64, Uuid, ExplainPrepKind, AuthoredCopperPrep)>,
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
            prep: None,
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

    /// Ensure the cache holds the current `rules.explain` response for `(revision, board, object, mode)`,
    /// warming the snapshot's revision-keyed authored copper cache within a bounded per-frame budget
    /// when needed so render never runs an unbounded synchronous full-board island build.
    fn ensure_loaded(&mut self, ctx: &egui::Context, session: &mut Session, board: Uuid, object: &str, revision: u64) -> LoadState {
        let key = CacheKey { revision, board, object: object.to_owned(), mode: self.mode };
        if self.cache.as_ref().is_some_and(|entry| entry.key == key) {
            return LoadState::Ready;
        }
        if let Some(snapshot) = session.snapshot()
            && let Some(needed) = snapshot.explain_prep_needed(board, object)
        {
            let target = snapshot.boards().find(|view| view.target.board == board).map(|view| view.target);
            if let Some(target) = target {
                let stale = self.prep.as_ref().is_none_or(|(rev, b, kind, _)| *rev != revision || *b != board || *kind != needed);
                if stale {
                    let prep = match needed {
                        ExplainPrepKind::AuthorityOnly => AuthoredCopperPrep::new_authority_only(snapshot, target),
                        ExplainPrepKind::FullCopper => AuthoredCopperPrep::new(snapshot, target),
                    };
                    self.prep = Some((revision, board, needed, prep));
                }
                if let Some((_, _, _, prep)) = self.prep.as_mut()
                    && !prep.step(COPPER_PREP_BUDGET)
                {
                    // Drop any response from a prior selection or revision so stale data is never shown.
                    self.cache = None;
                    ctx.request_repaint();
                    return LoadState::Pending;
                }
                self.prep = None;
            }
        } else if self.prep.as_ref().is_some_and(|(rev, b, _, _)| *rev != revision || *b != board) {
            self.prep = None;
        }

        let params = json!({"board": board, "object": object, "mode": self.mode.as_str()});
        let response = session.execute(design_rules::EXPLAIN, &params).map_err(|error| error.to_string());
        self.cache = Some(CacheEntry { key, response });
        #[cfg(test)]
        {
            self.lookups += 1;
        }
        LoadState::Ready
    }

    /// Render the collapsible, read-only Design rules explanation for one selected copper object.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn show(&mut self, ui: &mut Ui, session: &mut Session, board: Uuid, object: &str, unit: units::Unit, view: ViewId, revision: u64) {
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

        if matches!(self.ensure_loaded(ui.ctx(), session, board, object, revision), LoadState::Pending) {
            ui.add(egui::Label::new(shell::dim("Resolving copper connectivity…")).wrap());
            return;
        }
        let Some(entry) = &self.cache else {
            return;
        };
        let value = match &entry.response {
            Ok(value) => value,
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
                    || kind.get("derived").is_some_and(|derived| !derived.is_null())
            })
            .collect();
        let excluded_pairs = value["class_pair_rules_excluded"].as_u64().unwrap_or(0);
        let unevaluated = value["unevaluated_scope_dimensions"].as_array().map(Vec::as_slice).unwrap_or_default();

        if relevant.is_empty() {
            if unevaluated.is_empty() {
                ui.add(egui::Label::new(shell::dim(format!("No scoped design rules apply in {} mode.", self.mode.as_str()))).wrap());
            } else {
                ui.add(
                    egui::Label::new(shell::dim(format!(
                        "No evaluated scoped design rules apply in {} mode (scope incomplete).",
                        self.mode.as_str()
                    )))
                    .wrap(),
                );
                show_unevaluated(ui, unevaluated);
            }
            if excluded_pairs > 0 {
                ui.add(egui::Label::new(shell::dim(format!("{excluded_pairs} pairwise class-pair rule(s) excluded (single-object view)."))).wrap());
            }
            return;
        }

        if !unevaluated.is_empty() {
            ui.add(egui::Label::new(shell::dim("Incomplete scope — omitted selector may exclude stricter rules:")).wrap());
            show_unevaluated(ui, unevaluated);
        }

        let mut toggled_kind: Option<String> = None;
        egui::ScrollArea::vertical().id_salt(("design_rule_explain", view.0, object)).max_height(240.0).show(ui, |ui| {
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
                let related_rules = kind["related_rules"].as_array().map(Vec::as_slice).unwrap_or_default();
                let derived = kind.get("derived").filter(|value| !value.is_null());

                let expanded = status == "conflict" || status == "unresolved" || self.expanded_kinds.contains(kind_id);
                let value_summary = match (status, effective) {
                    ("resolved", Some(nm)) => {
                        let formatted = units::label(nm, unit);
                        if active_rules.is_empty() && derived.is_some() {
                            format!("{formatted} (current sizing)")
                        } else if combining {
                            format!("{formatted} (combined)")
                        } else {
                            formatted
                        }
                    }
                    ("conflict", _) => "Conflict".to_owned(),
                    ("unresolved", _) => {
                        let why = derived.and_then(|d| d["status"].as_str()).unwrap_or("unresolved");
                        format!("Unresolved ({why})")
                    }
                    _ => "No active rule".to_owned(),
                };
                let marker = if expanded { "▾" } else { "▸" };
                let row_text = format!("{marker} {}: {value_summary}", kind_label(kind_id));
                let row_response = ui.selectable_label(expanded, row_text);
                automation::publish(ui, &row_response, format!("{scope}:kind:{kind_id}"));
                if row_response.clicked() && status != "conflict" && status != "unresolved" {
                    toggled_kind = Some(kind_id.to_owned());
                }

                if !active_rules.is_empty() {
                    let summary = active_rules
                        .iter()
                        .map(|rule| {
                            format!(
                                "{} [{}] ({})",
                                rule["name"].as_str().unwrap_or("Rule"),
                                format_rule_identity(rule),
                                format_source(&rule["source"])
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    ui.add(egui::Label::new(shell::dim(format!("Active: {summary}"))).wrap());
                }
                if let Some(derived) = derived {
                    let derived_status = derived["status"].as_str().unwrap_or("unresolved");
                    if let Some(nm) = derived["value_nm"].as_i64() {
                        let method = derived["method"].as_str().unwrap_or("current sizing");
                        let current_a = derived["current_a"].as_str().unwrap_or("?");
                        let rise_k = derived["rise_k"].as_str().unwrap_or("?");
                        ui.add(
                            egui::Label::new(shell::dim(format!(
                                "Derived floor: {} ({method}, {current_a} A, {rise_k} K, {derived_status})",
                                units::label(nm, unit)
                            )))
                            .wrap(),
                        );
                    } else {
                        ui.add(egui::Label::new(shell::error(format!("Derived width unresolved: {derived_status}"))).wrap());
                    }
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
                            let outranked = entry["outranked_by"].as_str().map(|axis| format!(" by {axis}")).unwrap_or_default();
                            let header =
                                format!("{name} — {} [{outcome} · {entry_status}{outranked}] ({level}, p{priority})", units::label(value_nm, unit));
                            let identity = format!("Rule {} · {}", format_rule_identity(entry), format_source(&entry["source"]));
                            let response = if entry_status == "conflicting" {
                                ui.add(egui::Label::new(shell::error(header)).wrap())
                            } else {
                                ui.add(egui::Label::new(header).wrap())
                            };
                            response.on_hover_text(&identity);
                            ui.add(egui::Label::new(shell::dim(identity)).wrap());
                            if let Some(reason) = entry["reason"].as_str() {
                                ui.add(egui::Label::new(shell::dim(reason)).wrap());
                            }
                        }
                        if !related_rules.is_empty() {
                            ui.add(egui::Label::new(shell::dim("Related conflict rule(s):")).wrap());
                            for related in related_rules {
                                let name = related["name"].as_str().unwrap_or("Rule");
                                let rel_kind = related["kind"].as_str().unwrap_or("");
                                let value_nm = related["value_nm"].as_i64().unwrap_or(0);
                                let rel_status = related["status"].as_str().unwrap_or("conflicting");
                                let level = related["level"].as_str().unwrap_or("");
                                let priority = related["priority"].as_u64().unwrap_or(0);
                                let header = format!(
                                    "{name} ({}) — {} [{rel_status}] ({level}, p{priority})",
                                    kind_label(rel_kind),
                                    units::label(value_nm, unit)
                                );
                                let identity = format!("Rule {} · {}", format_rule_identity(related), format_source(&related["source"]));
                                let response = if rel_status == "less_restrictive" {
                                    ui.add(egui::Label::new(shell::dim(header)).wrap())
                                } else {
                                    ui.add(egui::Label::new(shell::error(header)).wrap())
                                };
                                response.on_hover_text(&identity);
                                ui.add(egui::Label::new(shell::dim(identity)).wrap());
                                if let Some(reason) = related["reason"].as_str() {
                                    ui.add(egui::Label::new(shell::dim(reason)).wrap());
                                }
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

        if let Some(kind_id) = toggled_kind {
            if self.expanded_kinds.contains(&kind_id) {
                self.expanded_kinds.remove(&kind_id);
            } else {
                self.expanded_kinds.insert(kind_id);
            }
        }
    }
}

fn show_unevaluated(ui: &mut Ui, unevaluated: &[Value]) {
    for item in unevaluated {
        if let Some(reason) = item["reason"].as_str() {
            ui.add(egui::Label::new(shell::dim(reason)).wrap());
        }
    }
}

fn format_rule_identity(rule: &Value) -> String {
    let id = rule["id"].as_str().unwrap_or("unknown");
    let rev = rule["revision"].as_u64().unwrap_or(1);
    format!("{id} r{rev}")
}

fn format_source(source: &Value) -> String {
    match source["kind"].as_str() {
        Some("rule_set") => {
            let name = source["name"].as_str().unwrap_or("Rule set");
            let id = source["id"].as_str().unwrap_or("unknown");
            let rev = source["revision"].as_u64().unwrap_or(1);
            format!("set: {name} ({id} r{rev})")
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
