//! Read-only "Design rules" explanation section inside the Board Properties inspector.
//!
//! Executes the exact same `rules.explain` engine command exposed over MCP, cached per
//! `(history_root, revision, board, object, mode)`, so Properties and MCP never diverge. On native
//! targets, cold snapshot preparation and explanation run off the UI thread on an immutable
//! `Arc<Project>` snapshot with cancellation and strict `(history_root, revision, board, object, mode)`
//! stale-result checks so no bulk connectivity graph, accepted terminal index, or copper island
//! work ever runs on the render thread. Browser builds fall back to bounded cooperative preparation.
use crate::editor_view::ViewId;
use egui::Ui;
use pcbcraft_chrome::{automation, shell, units};
#[cfg(target_arch = "wasm32")]
use pcbcraft_engine::{board::track::AuthoredCopperPrep, design_rules::ExplainPrepKind};
use pcbcraft_engine::{
    Session,
    design_rules::{self, Mode},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use uuid::Uuid;

/// Maximum cooperative preparation units advanced per render frame on browser builds.
#[cfg(target_arch = "wasm32")]
const COPPER_PREP_BUDGET: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheKey {
    history_root: u64,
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

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct PendingExplain {
    key: CacheKey,
    cancel: Arc<AtomicBool>,
    receiver: Receiver<Result<Value, String>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for PendingExplain {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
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
    #[cfg(not(target_arch = "wasm32"))]
    pending: Option<PendingExplain>,
    #[cfg(target_arch = "wasm32")]
    prep: Option<(u64, u64, Uuid, ExplainPrepKind, AuthoredCopperPrep)>,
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
            #[cfg(not(target_arch = "wasm32"))]
            pending: None,
            #[cfg(target_arch = "wasm32")]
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

    /// Ensure the cache holds the current `rules.explain` response for `(history_root, revision, board, object, mode)`.
    /// On native targets, cold preparation runs off the UI thread on an immutable `Arc<Project>`
    /// snapshot so no bulk graph, terminal-index, or island build runs on the render thread.
    fn ensure_loaded(&mut self, ctx: &egui::Context, session: &mut Session, board: Uuid, object: &str, revision: u64) -> LoadState {
        let history_root = session.history_root_revision();
        let key = CacheKey { history_root, revision, board, object: object.to_owned(), mode: self.mode };
        if self.cache.as_ref().is_some_and(|entry| entry.key == key) {
            return LoadState::Ready;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(pending) = &self.pending {
                if pending.key == key {
                    match pending.receiver.try_recv() {
                        Ok(response) => {
                            self.pending = None;
                            self.cache = Some(CacheEntry { key, response });
                            #[cfg(test)]
                            {
                                self.lookups += 1;
                            }
                            return LoadState::Ready;
                        }
                        Err(TryRecvError::Empty) => {
                            self.cache = None;
                            #[cfg(test)]
                            ctx.request_repaint();
                            #[cfg(not(test))]
                            ctx.request_repaint_after(std::time::Duration::from_millis(8));
                            return LoadState::Pending;
                        }
                        Err(TryRecvError::Disconnected) => {
                            self.pending = None;
                            self.cache = Some(CacheEntry { key, response: Err("Rule explanation worker stopped unexpectedly.".to_owned()) });
                            return LoadState::Ready;
                        }
                    }
                }
                // Drop stale in-flight request so its reply can never be installed for a newer key.
                self.pending = None;
            }

            if let Some(snapshot) = session.snapshot()
                && snapshot.explain_prep_needed(board, object).is_some()
            {
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = Arc::clone(&cancel);
                let (tx, rx) = mpsc::sync_channel(1);
                let worker_ctx = ctx.clone();
                let worker_key = key.clone();
                let spawned = std::thread::Builder::new().name("pcbcraft-rule-explain".into()).spawn(move || {
                    if worker_cancel.load(Ordering::Acquire) {
                        return;
                    }
                    let request = design_rules::ExplainRequest {
                        board: worker_key.board,
                        mode: worker_key.mode,
                        object: Some(worker_key.object),
                        net: None,
                        part_instance: None,
                        object_kind: None,
                        layer: None,
                        at: None,
                        kind: None,
                        include_non_matching: false,
                    };
                    let response = snapshot
                        .explain_design_rules(&request)
                        .map(|explanation| {
                            let mut result = json!(explanation);
                            result["revision"] = json!(worker_key.revision);
                            result
                        })
                        .map_err(|error| error.to_string());
                    if !worker_cancel.load(Ordering::Acquire) {
                        let _ = tx.try_send(response);
                        worker_ctx.request_repaint();
                    }
                });
                match spawned {
                    Ok(_) => {
                        self.cache = None;
                        self.pending = Some(PendingExplain { key, cancel, receiver: rx });
                        #[cfg(test)]
                        ctx.request_repaint();
                        #[cfg(not(test))]
                        ctx.request_repaint_after(std::time::Duration::from_millis(8));
                        return LoadState::Pending;
                    }
                    Err(error) => {
                        self.cache = Some(CacheEntry { key, response: Err(format!("Could not start rule explanation worker: {error}")) });
                        return LoadState::Ready;
                    }
                }
            }
        }

        #[cfg(target_arch = "wasm32")]
        {
            if let Some(snapshot) = session.snapshot()
                && let Some(needed) = snapshot.explain_prep_needed(board, object)
            {
                let target = snapshot.boards().find(|view| view.target.board == board).map(|view| view.target);
                if let Some(target) = target {
                    let stale = self
                        .prep
                        .as_ref()
                        .is_none_or(|(root, rev, b, kind, _)| *root != history_root || *rev != revision || *b != board || *kind != needed);
                    if stale {
                        let prep = match needed {
                            ExplainPrepKind::AuthorityOnly => AuthoredCopperPrep::new_authority_only(snapshot, target),
                            ExplainPrepKind::FullCopper => AuthoredCopperPrep::new(snapshot, target),
                        };
                        self.prep = Some((history_root, revision, board, needed, prep));
                    }
                    if let Some((_, _, _, _, prep)) = self.prep.as_mut()
                        && !prep.step(COPPER_PREP_BUDGET)
                    {
                        self.cache = None;
                        ctx.request_repaint();
                        return LoadState::Pending;
                    }
                    self.prep = None;
                }
            } else if self.prep.as_ref().is_some_and(|(root, rev, b, _, _)| *root != history_root || *rev != revision || *b != board) {
                self.prep = None;
            }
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
                let related_derived = kind.get("related_derived").filter(|value| !value.is_null());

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
                    let owner = format_derived_source(&derived["source"]);
                    if let Some(nm) = derived["value_nm"].as_i64() {
                        let method = derived["method"].as_str().unwrap_or("current sizing");
                        let current_a = derived["current_a"].as_str().unwrap_or("?");
                        let rise_k = derived["rise_k"].as_str().unwrap_or("?");
                        ui.add(
                            egui::Label::new(shell::dim(format!(
                                "Derived floor: {} from {owner} ({method}, {current_a} A, {rise_k} K, {derived_status})",
                                units::label(nm, unit)
                            )))
                            .wrap(),
                        );
                    } else {
                        ui.add(egui::Label::new(shell::error(format!("Derived width unresolved ({owner}): {derived_status}"))).wrap());
                    }
                }
                if let Some(rel) = related_derived {
                    let rel_derived = &rel["derived"];
                    let owner = format_derived_source(&rel_derived["source"]);
                    let binding = rel["binding"].as_bool().unwrap_or(false);
                    if let Some(nm) = rel_derived["value_nm"].as_i64() {
                        let text = format!("Derived min width: {} from {owner}", units::label(nm, unit));
                        if binding {
                            ui.add(egui::Label::new(shell::error(text)).wrap());
                        } else {
                            ui.add(egui::Label::new(shell::dim(text)).wrap());
                        }
                    } else if let Some(rel_status) = rel_derived["status"].as_str() {
                        ui.add(egui::Label::new(shell::dim(format!("Derived min width ({owner}): {rel_status}"))).wrap());
                    }
                    if expanded && let Some(reason) = rel["reason"].as_str() {
                        ui.add(egui::Label::new(shell::dim(reason)).wrap());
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

fn format_derived_source(source: &Value) -> String {
    if let Some(net) = source.get("net").and_then(Value::as_str) {
        return format!("net {net}");
    }
    if let Some(classes) = source.get("net_classes").and_then(Value::as_array) {
        let ids: Vec<&str> = classes.iter().filter_map(Value::as_str).collect();
        return match ids.as_slice() {
            [only] => format!("net class {only}"),
            many if !many.is_empty() => format!("net classes {}", many.join(", ")),
            _ => "net class".to_owned(),
        };
    }
    "current sizing".to_owned()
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use pcbcraft_engine::{
        board::{
            track::take_synchronous_contact_builds,
            update::{INITIALIZE_BASELINE, take_terminal_net_index_builds},
        },
        design_rules::ExplainPrepKind,
        net_labels::take_named_graph_builds,
        nets::{take_graph_builder_steps, take_sync_graph_builds},
        persistence::{decode_documents, encode_documents},
    };

    /// F3 regression: with genuinely cold `named_graph`, cold `BoardNetAuthority`, and cold
    /// `authored_copper` on a freshly decoded accepted-baseline project (16 independent networks),
    /// driving `rule_explain::State::show` on the UI thread performs ZERO `build_named_graph`,
    /// ZERO `GraphBuilder::step`, ZERO `Graph::build`, ZERO `terminal_net_index`, and ZERO
    /// synchronous copper-island builds on the UI thread across every frame, warms the shared
    /// snapshot caches on the background worker thread, and matches `rules.explain` identically.
    #[test]
    fn cold_named_graph_and_accepted_baseline_prepare_off_ui_thread() {
        let mut session = Session::default();
        let run_edit = |session: &mut Session, cmd: &str, mut params: Value| {
            params["expected_revision"] = json!(session.revision());
            session.apply(cmd, &params).unwrap();
        };
        session.apply("project.new", &json!({"create_board": true})).unwrap();
        run_edit(&mut session, pcbcraft_engine::INITIALIZE_BOARD_SETUP, json!({"copper_layers": 2}));

        let mut placed_fps = Vec::new();
        for pair in 0..16_i64 {
            let y = pair * 15_000_000;
            run_edit(&mut session, pcbcraft_engine::PLACE_SYMBOL, json!({"definition": "resistor", "x_nm": 0, "y_nm": y}));
            let sym_a = session.project().unwrap().symbols().last().unwrap().id();
            run_edit(&mut session, pcbcraft_engine::PLACE_SYMBOL, json!({"definition": "resistor", "x_nm": 20_000_000, "y_nm": y}));
            let sym_b = session.project().unwrap().symbols().last().unwrap().id();
            run_edit(
                &mut session,
                pcbcraft_engine::CONNECT_PINS,
                json!({"from": {"symbol": sym_a, "terminal": "1"}, "to": {"symbol": sym_b, "terminal": "1"}}),
            );
            run_edit(
                &mut session,
                pcbcraft_engine::PLACE_FOOTPRINT,
                json!({"symbol": sym_a, "definition": "resistor-0402", "mapping": {"1": "1", "2": "2"}, "x_nm": pair * 4_000_000, "y_nm": 0}),
            );
            placed_fps.push(session.project().unwrap().boards().next().unwrap().footprint_ids().last().unwrap());
            run_edit(
                &mut session,
                pcbcraft_engine::PLACE_FOOTPRINT,
                json!({"symbol": sym_b, "definition": "resistor-0402", "mapping": {"1": "1", "2": "2"}, "x_nm": pair * 4_000_000, "y_nm": 6_000_000}),
            );
        }
        run_edit(&mut session, INITIALIZE_BASELINE, json!({}));

        let board = session.project().unwrap().board_target().unwrap().board;
        run_edit(
            &mut session,
            design_rules::CREATE,
            json!({"definition": {"name": "Pad Clearance", "kind": "clearance_nm", "scope": {"boards": [board], "object_kinds": ["pad"]}, "value_nm": 275_000, "priority": 0, "enabled": {"live": true, "full": true}}}),
        );

        // Round-trip through split documents and clear transient snapshot caches so the opened
        // snapshot starts with genuinely cold `named_graph`, `BoardNetAuthority`, and `authored_copper`.
        let docs = encode_documents(session.snapshot().unwrap()).unwrap();
        let cold = decode_documents(&docs).unwrap().with_cold_explain_caches();
        let pad_addr = format!("{}:1", placed_fps[0]);
        assert!(!cold.has_cached_named_graph(), "cold snapshot must start with cold named_graph");
        assert!(!cold.has_cached_board_net_authority(), "decoded snapshot must start with cold BoardNetAuthority");
        assert!(!cold.has_cached_authored_copper(), "decoded snapshot must start with cold authored_copper");
        assert_eq!(cold.explain_prep_needed(board, &pad_addr), Some(ExplainPrepKind::FullCopper));

        session.open_snapshot(cold);
        let snap = session.snapshot().unwrap();
        assert!(!snap.has_cached_named_graph(), "open_snapshot must preserve cold named_graph");

        let ctx = egui::Context::default();
        pcbcraft_chrome::install(&ctx);
        let mut state = State::default();
        let revision = session.revision();

        // Reset all UI-thread counters before the first frame.
        take_named_graph_builds();
        take_graph_builder_steps();
        take_sync_graph_builds();
        take_terminal_net_index_builds();
        take_synchronous_contact_builds();

        let mut saw_pending = false;
        for _ in 0..400 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    state.show(ui, &mut session, board, &pad_addr, units::Unit::Mm, ViewId(1), revision);
                });
            });
            output.textures_delta.clear();
            assert_eq!(take_named_graph_builds(), 0, "F3: cold named_graph must never build on the UI thread");
            assert_eq!(take_graph_builder_steps(), 0, "F3: GraphBuilder must never step on the UI thread");
            assert_eq!(take_sync_graph_builds(), 0, "F3: Graph::build must never run on the UI thread");
            assert_eq!(take_terminal_net_index_builds(), 0, "F2: terminal_net_index must never build on the UI thread");
            assert_eq!(take_synchronous_contact_builds(), 0, "F3: copper islands must never build on the UI thread");
            if state.cached_response().is_some() {
                break;
            }
            saw_pending = true;
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        assert!(saw_pending, "cold snapshot must yield at least one pending frame before worker completes");
        assert!(snap.has_cached_named_graph(), "worker thread must have warmed named_graph on the shared snapshot");
        assert!(snap.has_cached_authored_copper(), "worker thread must have warmed authored_copper on the shared snapshot");
        assert_eq!(snap.explain_prep_needed(board, &pad_addr), None);
        let mcp = session.execute(design_rules::EXPLAIN, &json!({"board": board, "object": pad_addr, "mode": "live"})).unwrap();
        assert_eq!(state.cached_response().expect("cached explanation after worker finishes"), &mcp);

        // Reopening a fresh cold snapshot advances history_root_revision and invalidates the cache.
        let reopened = decode_documents(&docs).unwrap().with_cold_explain_caches();
        assert!(!reopened.has_cached_named_graph());
        session.open_snapshot(reopened);
        let reopened_rev = session.revision();
        let lookups_before = state.lookups;
        take_named_graph_builds();
        for _ in 0..400 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    state.show(ui, &mut session, board, &pad_addr, units::Unit::Mm, ViewId(1), reopened_rev);
                });
            });
            output.textures_delta.clear();
            assert_eq!(take_named_graph_builds(), 0, "F3: reopened cold named_graph must stay off UI thread");
            if state.lookups > lookups_before && state.cached_response().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(state.lookups > lookups_before, "reopening a snapshot must re-evaluate under the new history root");
        assert_eq!(state.cached_response().unwrap()["revision"], json!(reopened_rev));
    }
}
