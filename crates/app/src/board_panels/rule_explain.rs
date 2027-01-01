//! Read-only "Design rules" explanation section inside the Board Properties inspector.
//!
//! Executes the exact same `rules.explain` engine command exposed over MCP, cached per
//! `(history_root, revision, board, object, mode)`, so Properties and MCP never diverge. On native
//! targets, cold snapshot preparation and explanation run on one coalescing background worker per view,
//! with at most one replaceable pending request, cooperative cancellation between preparation
//! slices when the snapshot changes, preparation reuse across object/mode changes on the same
//! snapshot, and strict `(history_root, revision, board, object, mode)` stale-result checks. A panic
//! during a request is caught and shown as an error in the section; the worker keeps serving.
//! Browser builds fall back to bounded cooperative preparation (`AuthoredCopperPrep`).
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
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Condvar, Mutex};
use uuid::Uuid;

/// Maximum cooperative preparation units advanced per render frame on browser builds.
#[cfg(target_arch = "wasm32")]
const COPPER_PREP_BUDGET: usize = 2048;

/// Shown in place of an explanation when evaluating a request panicked on the worker.
#[cfg(not(target_arch = "wasm32"))]
const WORKER_STOPPED: &str = "Rule explanation worker stopped unexpectedly.";

/// Cooperative preparation units per cancellation-check slice on the native background worker.
#[cfg(not(target_arch = "wasm32"))]
const NATIVE_PREP_SLICE: usize = 64;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrepKey {
    history_root: u64,
    revision: u64,
    board: Uuid,
    kind: ExplainPrepKind,
}

#[cfg(not(target_arch = "wasm32"))]
struct WorkerRequest {
    key: CacheKey,
    prep_key: PrepKey,
    snapshot: Arc<pcbcraft_engine::Project>,
    target: pcbcraft_engine::board::view::BoardTarget,
    ctx: egui::Context,
}

#[cfg(not(target_arch = "wasm32"))]
struct WorkerState {
    pending: Option<WorkerRequest>,
    active_key: Option<CacheKey>,
    completed: Option<(CacheKey, Result<Value, String>)>,
    shutdown: bool,
    #[cfg(test)]
    builds_started: usize,
    #[cfg(test)]
    builds_completed: usize,
    #[cfg(test)]
    builds_abandoned: usize,
    #[cfg(test)]
    hold: Option<Arc<TestHold>>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Debug)]
struct TestHold {
    entered: Mutex<bool>,
    entered_cv: Condvar,
    released: Mutex<bool>,
    released_cv: Condvar,
    /// Panic on the worker once released, standing in for a defect in preparation or evaluation.
    fail: bool,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl TestHold {
    fn new() -> Self {
        Self { entered: Mutex::new(false), entered_cv: Condvar::new(), released: Mutex::new(false), released_cv: Condvar::new(), fail: false }
    }

    fn failing() -> Self {
        Self { fail: true, ..Self::new() }
    }

    fn pause_worker(&self) {
        {
            let mut entered = self.entered.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *entered = true;
            self.entered_cv.notify_all();
        }
        let mut released = self.released.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*released {
            released = self.released_cv.wait(released).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn wait_entered(&self) {
        let mut entered = self.entered.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*entered {
            entered = self.entered_cv.wait(entered).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn release(&self) {
        let mut released = self.released.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *released = true;
        self.released_cv.notify_all();
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ExplainWorker {
    shared: Arc<(Mutex<WorkerState>, Condvar)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for ExplainWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExplainWorker").finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ExplainWorker {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.shutdown = true;
        state.pending = None;
        #[cfg(test)]
        if let Some(hold) = state.hold.take() {
            hold.release();
        }
        cv.notify_all();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ExplainWorker {
    fn spawn(#[cfg(test)] hold: Option<Arc<TestHold>>) -> Result<Self, std::io::Error> {
        let shared = Arc::new((
            Mutex::new(WorkerState {
                pending: None,
                active_key: None,
                completed: None,
                shutdown: false,
                #[cfg(test)]
                builds_started: 0,
                #[cfg(test)]
                builds_completed: 0,
                #[cfg(test)]
                builds_abandoned: 0,
                #[cfg(test)]
                hold,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        std::thread::Builder::new().name("pcbcraft-rule-explain".into()).spawn(move || {
            Self::run(worker_shared);
        })?;
        Ok(Self { shared })
    }

    fn run(shared: Arc<(Mutex<WorkerState>, Condvar)>) {
        let (lock, cv) = &*shared;
        loop {
            let req = {
                let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while state.pending.is_none() && !state.shutdown {
                    state = cv.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if state.shutdown {
                    return;
                }
                let Some(req) = state.pending.take() else {
                    continue;
                };
                state.active_key = Some(req.key.clone());
                #[cfg(test)]
                {
                    state.builds_started += 1;
                }
                req
            };

            let ctx = req.ctx.clone();
            let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::serve(&shared, req)));
            if served.is_err() {
                let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(key) = state.active_key.take()
                    && !state.shutdown
                    && state.pending.is_none()
                {
                    state.completed = Some((key, Err(WORKER_STOPPED.to_owned())));
                    drop(state);
                    ctx.request_repaint();
                }
            }
        }
    }

    /// Prepare the snapshot in slices and publish one explanation. Returns without publishing when
    /// the view closed or a newer request made this snapshot obsolete.
    fn serve(shared: &(Mutex<WorkerState>, Condvar), mut req: WorkerRequest) {
        let (lock, _) = shared;
        #[cfg(test)]
        {
            let hold = {
                let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.hold.take()
            };
            if let Some(hold) = hold {
                hold.pause_worker();
                assert!(!hold.fail, "injected worker failure");
            }
        }

        let mut prep = match req.prep_key.kind {
            ExplainPrepKind::AuthorityOnly => AuthoredCopperPrep::new_authority_only(Arc::clone(&req.snapshot), req.target),
            ExplainPrepKind::FullCopper => AuthoredCopperPrep::new(Arc::clone(&req.snapshot), req.target),
        };

        let mut abandoned = false;
        while !prep.is_done() {
            let should_abandon = {
                let state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.shutdown
                    || state.pending.as_ref().is_some_and(|next| {
                        next.prep_key.history_root != req.prep_key.history_root
                            || next.prep_key.revision != req.prep_key.revision
                            || next.prep_key.board != req.prep_key.board
                            || (next.prep_key.kind == ExplainPrepKind::FullCopper && req.prep_key.kind == ExplainPrepKind::AuthorityOnly)
                    })
            };
            if should_abandon {
                abandoned = true;
                break;
            }
            let _ = prep.step(NATIVE_PREP_SLICE);
        }

        if abandoned {
            let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_key = None;
            #[cfg(test)]
            {
                state.builds_abandoned += 1;
            }
            return;
        }

        #[cfg(test)]
        {
            let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.builds_completed += 1;
        }

        // Reuse the just-warmed snapshot cache if a newer request on the same snapshot arrived.
        loop {
            let maybe_superseded = {
                let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.shutdown {
                    state.active_key = None;
                    return;
                }
                if let Some(next) = state.pending.as_ref() {
                    let same_snapshot = next.prep_key.history_root == req.prep_key.history_root
                        && next.prep_key.revision == req.prep_key.revision
                        && next.prep_key.board == req.prep_key.board
                        && (next.prep_key.kind == req.prep_key.kind || req.prep_key.kind == ExplainPrepKind::FullCopper);
                    if same_snapshot {
                        if let Some(next_req) = state.pending.take() {
                            state.active_key = Some(next_req.key.clone());
                            Some(Ok(next_req))
                        } else {
                            None
                        }
                    } else {
                        state.active_key = None;
                        Some(Err(()))
                    }
                } else {
                    None
                }
            };
            match maybe_superseded {
                Some(Ok(next_req)) => {
                    req = next_req;
                }
                Some(Err(())) => {
                    abandoned = true;
                    break;
                }
                None => break,
            }
        }
        if abandoned {
            return;
        }

        let request = design_rules::ExplainRequest {
            board: req.key.board,
            mode: req.key.mode,
            object: Some(req.key.object.clone()),
            net: None,
            part_instance: None,
            object_kind: None,
            layer: None,
            at: None,
            kind: None,
            include_non_matching: false,
        };
        let response = req
            .snapshot
            .explain_design_rules(&request)
            .map(|explanation| {
                let mut result = json!(explanation);
                result["revision"] = json!(req.key.revision);
                result
            })
            .map_err(|error| error.to_string());

        let ctx = req.ctx.clone();
        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_key = None;
        if !state.shutdown && state.pending.is_none() {
            state.completed = Some((req.key, response));
            drop(state);
            ctx.request_repaint();
        }
    }

    fn take_completed(&self, key: &CacheKey) -> Option<Result<Value, String>> {
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.completed.as_ref().is_some_and(|(done_key, _)| done_key == key) {
            return state.completed.take().map(|(_, response)| response);
        }
        None
    }

    fn is_working_on(&self, key: &CacheKey) -> bool {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending.as_ref().is_some_and(|req| &req.key == key) || (state.pending.is_none() && state.active_key.as_ref() == Some(key))
    }

    fn submit(&self, req: WorkerRequest) {
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.completed = None;
        state.pending = Some(req);
        cv.notify_one();
    }

    #[cfg(test)]
    fn stats(&self) -> (usize, usize, usize) {
        let (lock, _) = &*self.shared;
        let state = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.builds_started, state.builds_completed, state.builds_abandoned)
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
    worker: Option<ExplainWorker>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    next_hold: Option<Arc<TestHold>>,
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
            worker: None,
            #[cfg(all(test, not(target_arch = "wasm32")))]
            next_hold: None,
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
    /// On native targets, cold preparation runs on one coalescing background worker on an immutable
    /// `Arc<Project>` snapshot so no bulk graph, terminal-index, or island build runs on the render thread.
    fn ensure_loaded(&mut self, ctx: &egui::Context, session: &mut Session, board: Uuid, object: &str, revision: u64) -> LoadState {
        let history_root = session.history_root_revision();
        let key = CacheKey { history_root, revision, board, object: object.to_owned(), mode: self.mode };
        if self.cache.as_ref().is_some_and(|entry| entry.key == key) {
            return LoadState::Ready;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(worker) = &self.worker {
                if let Some(response) = worker.take_completed(&key) {
                    self.cache = Some(CacheEntry { key, response });
                    #[cfg(test)]
                    {
                        self.lookups += 1;
                    }
                    return LoadState::Ready;
                }
                if worker.is_working_on(&key) {
                    self.cache = None;
                    #[cfg(test)]
                    ctx.request_repaint();
                    #[cfg(not(test))]
                    ctx.request_repaint_after(std::time::Duration::from_millis(8));
                    return LoadState::Pending;
                }
            }

            if let Some(snapshot) = session.snapshot()
                && let Some(prep_kind) = snapshot.explain_prep_needed(board, object)
                && let Some(target) = snapshot.boards().find(|view| view.target.board == board).map(|view| view.target)
            {
                if self.worker.is_none() {
                    #[cfg(test)]
                    let hold = self.next_hold.take();
                    match ExplainWorker::spawn(
                        #[cfg(test)]
                        hold,
                    ) {
                        Ok(worker) => self.worker = Some(worker),
                        Err(error) => {
                            self.cache = Some(CacheEntry { key, response: Err(format!("Could not start rule explanation worker: {error}")) });
                            return LoadState::Ready;
                        }
                    }
                }
                if let Some(worker) = &self.worker {
                    worker.submit(WorkerRequest {
                        key: key.clone(),
                        prep_key: PrepKey { history_root, revision, board, kind: prep_kind },
                        snapshot: Arc::clone(&snapshot),
                        target,
                        ctx: ctx.clone(),
                    });
                    self.cache = None;
                    #[cfg(test)]
                    ctx.request_repaint();
                    #[cfg(not(test))]
                    ctx.request_repaint_after(std::time::Duration::from_millis(8));
                    return LoadState::Pending;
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

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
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
        take_graph_builder_steps();
        take_sync_graph_builds();
        take_terminal_net_index_builds();
        take_synchronous_contact_builds();
        for _ in 0..400 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    state.show(ui, &mut session, board, &pad_addr, units::Unit::Mm, ViewId(1), reopened_rev);
                });
            });
            output.textures_delta.clear();
            assert_eq!(take_named_graph_builds(), 0, "F3: reopened cold named_graph must stay off UI thread");
            assert_eq!(take_graph_builder_steps(), 0, "F3: reopened GraphBuilder must stay off UI thread");
            assert_eq!(take_sync_graph_builds(), 0, "F3: reopened Graph::build must stay off UI thread");
            assert_eq!(take_terminal_net_index_builds(), 0, "F2: reopened terminal_net_index must stay off UI thread");
            assert_eq!(take_synchronous_contact_builds(), 0, "F3: reopened copper islands must stay off UI thread");
            if state.lookups > lookups_before && state.cached_response().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(state.lookups > lookups_before, "reopening a snapshot must re-evaluate under the new history root");
        assert_eq!(state.cached_response().unwrap()["revision"], json!(reopened_rev));
    }

    /// F1 regression: holding request A in progress while churning object, mode, and revision
    /// must bound background execution to one coalescing worker, abandon obsolete snapshot
    /// preparation without stale cache replacement, and display only the latest payload.
    #[test]
    fn native_worker_coalesces_churn_and_abandons_obsolete_snapshots() {
        let mut session = Session::default();
        let run_edit = |session: &mut Session, cmd: &str, mut params: Value| {
            params["expected_revision"] = json!(session.revision());
            session.apply(cmd, &params).unwrap();
        };
        session.apply("project.new", &json!({"create_board": true})).unwrap();
        run_edit(&mut session, pcbcraft_engine::INITIALIZE_BOARD_SETUP, json!({"copper_layers": 2}));
        let mut placed_fps = Vec::new();
        for i in 0..4_i64 {
            run_edit(&mut session, pcbcraft_engine::PLACE_SYMBOL, json!({"definition": "resistor", "x_nm": i * 20_000_000, "y_nm": 0}));
            let sym = session.project().unwrap().symbols().last().unwrap().id();
            run_edit(
                &mut session,
                pcbcraft_engine::PLACE_FOOTPRINT,
                json!({"symbol": sym, "definition": "resistor-0402", "mapping": {"1": "1", "2": "2"}, "x_nm": 10_000_000 + i * 5_000_000, "y_nm": 10_000_000}),
            );
            placed_fps.push(session.project().unwrap().boards().next().unwrap().footprint_ids().last().unwrap());
        }
        run_edit(&mut session, INITIALIZE_BASELINE, json!({}));

        let board = session.project().unwrap().board_target().unwrap().board;
        let docs_v1 = encode_documents(session.snapshot().unwrap()).unwrap();
        run_edit(
            &mut session,
            design_rules::CREATE,
            json!({"definition": {"name": "Latest Clearance", "kind": "clearance_nm", "scope": {"boards": [board], "object_kinds": ["pad"]}, "value_nm": 310_000, "priority": 0, "enabled": {"live": true, "full": true}}}),
        );
        let docs_v2 = encode_documents(session.snapshot().unwrap()).unwrap();

        let snap_v1 = decode_documents(&docs_v1).unwrap().with_cold_explain_caches();
        let snap_v2 = decode_documents(&docs_v2).unwrap().with_cold_explain_caches();
        let pad_a = format!("{}:1", placed_fps[0]);
        let pad_b = format!("{}:1", placed_fps[1]);
        let pad_c = format!("{}:1", placed_fps[2]);

        session.open_snapshot(Arc::clone(&snap_v1));
        let rev_v1 = session.revision();

        let ctx = egui::Context::default();
        pcbcraft_chrome::install(&ctx);
        let mut state = State::default();
        let hold = Arc::new(TestHold::new());
        state.next_hold = Some(Arc::clone(&hold));

        // Frame 1: start request A (snap_v1, pad_a, Live) and hold the worker before preparation.
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                state.show(ui, &mut session, board, &pad_a, units::Unit::Mm, ViewId(1), rev_v1);
            });
        });
        output.textures_delta.clear();
        hold.wait_entered();
        assert!(state.cached_response().is_none());

        // Churn object and mode on snap_v1 while A is held, then switch to snap_v2 with pad_c in Full mode.
        state.mode = Mode::Full;
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                state.show(ui, &mut session, board, &pad_b, units::Unit::Mm, ViewId(1), rev_v1);
            });
        });

        session.open_snapshot(Arc::clone(&snap_v2));
        let rev_v2 = session.revision();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                state.show(ui, &mut session, board, &pad_c, units::Unit::Mm, ViewId(1), rev_v2);
            });
        });

        // Release the worker; A must be abandoned without caching snap_v1, and only snap_v2/pad_c/Full completes.
        hold.release();
        for _ in 0..400 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    state.show(ui, &mut session, board, &pad_c, units::Unit::Mm, ViewId(1), rev_v2);
                });
            });
            output.textures_delta.clear();
            if state.cached_response().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let (started, completed, abandoned) = state.worker.as_ref().unwrap().stats();
        assert_eq!(abandoned, 1, "obsolete snap_v1 preparation must be abandoned before running");
        assert_eq!(completed, 1, "only the latest snapshot preparation must run to completion");
        assert_eq!(started, 2, "coalescing worker must start only A and the latest coalesced request");
        assert!(!snap_v1.has_cached_authored_copper(), "abandoned snap_v1 must not populate authored_copper cache");
        assert!(snap_v2.has_cached_authored_copper(), "latest snap_v2 must populate authored_copper cache");

        let expected = session.execute(design_rules::EXPLAIN, &json!({"board": board, "object": pad_c, "mode": "full"})).unwrap();
        assert_eq!(state.cached_response().expect("latest payload displayed"), &expected);
    }

    /// A one-part board whose snapshot has cold preparation caches, with both pad addresses.
    fn cold_pad_session() -> (Session, Uuid, [String; 2]) {
        let mut session = Session::default();
        session.apply("project.new", &json!({"create_board": true})).unwrap();
        for (command, mut params) in [
            (pcbcraft_engine::INITIALIZE_BOARD_SETUP, json!({"copper_layers": 2})),
            (pcbcraft_engine::PLACE_SYMBOL, json!({"definition": "resistor", "x_nm": 0, "y_nm": 0})),
        ] {
            params["expected_revision"] = json!(session.revision());
            session.apply(command, &params).unwrap();
        }
        let symbol = session.project().unwrap().symbols().last().unwrap().id();
        let place = json!({"symbol": symbol, "definition": "resistor-0402", "mapping": {"1": "1", "2": "2"}, "x_nm": 10_000_000, "y_nm": 10_000_000, "expected_revision": session.revision()});
        session.apply(pcbcraft_engine::PLACE_FOOTPRINT, &place).unwrap();
        let baseline = json!({"expected_revision": session.revision()});
        session.apply(INITIALIZE_BASELINE, &baseline).unwrap();
        let view = session.project().unwrap().boards().next().unwrap();
        let (board, footprint) = (view.target.board, view.footprint_ids().last().unwrap());
        let docs = encode_documents(session.snapshot().unwrap()).unwrap();
        session.open_snapshot(decode_documents(&docs).unwrap().with_cold_explain_caches());
        (session, board, [format!("{footprint}:1"), format!("{footprint}:2")])
    }

    /// Draw one frame of the section for `object` at the session's current revision.
    fn frame(ctx: &egui::Context, state: &mut State, session: &mut Session, board: Uuid, object: &str) {
        let revision = session.revision();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                state.show(ui, session, board, object, units::Unit::Mm, ViewId(1), revision);
            });
        });
        output.textures_delta.clear();
    }

    /// Draw frames until the section holds a reply or an error, for at most two seconds.
    fn settle(ctx: &egui::Context, state: &mut State, session: &mut Session, board: Uuid, object: &str) {
        for _ in 0..1000 {
            frame(ctx, state, session, board, object);
            if state.cache.is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the section stayed pending");
    }

    /// Changing the object and mode on one snapshot reuses the preparation already running: one
    /// build serves the latest selection, and the superseded selection is never shown.
    #[test]
    fn native_worker_reuses_one_build_for_a_changed_selection_on_the_same_snapshot() {
        let (mut session, board, [pad_a, pad_b]) = cold_pad_session();
        let ctx = egui::Context::default();
        pcbcraft_chrome::install(&ctx);
        let hold = Arc::new(TestHold::new());
        let mut state = State { next_hold: Some(Arc::clone(&hold)), ..State::default() };

        frame(&ctx, &mut state, &mut session, board, &pad_a);
        hold.wait_entered();
        state.mode = Mode::Full;
        frame(&ctx, &mut state, &mut session, board, &pad_b);
        assert!(state.cache.is_none());
        hold.release();
        settle(&ctx, &mut state, &mut session, board, &pad_b);

        assert_eq!(state.worker.as_ref().unwrap().stats(), (1, 1, 0), "one build must serve the changed selection");
        let expected = session.execute(design_rules::EXPLAIN, &json!({"board": board, "object": pad_b, "mode": "full"})).unwrap();
        assert_eq!(state.cached_response().expect("latest selection displayed"), &expected);
    }

    /// A panic while serving a request ends in a visible error rather than an endless pending
    /// state, and the same worker still answers the next request.
    #[test]
    fn native_worker_panic_shows_an_error_and_the_next_request_succeeds() {
        let (mut session, board, [pad_a, pad_b]) = cold_pad_session();
        let ctx = egui::Context::default();
        pcbcraft_chrome::install(&ctx);
        let hold = Arc::new(TestHold::failing());
        let mut state = State { next_hold: Some(Arc::clone(&hold)), ..State::default() };

        frame(&ctx, &mut state, &mut session, board, &pad_a);
        hold.wait_entered();
        hold.release();
        settle(&ctx, &mut state, &mut session, board, &pad_a);
        assert_eq!(state.cache.as_ref().unwrap().response, Err(WORKER_STOPPED.to_owned()));

        state.cache = None;
        frame(&ctx, &mut state, &mut session, board, &pad_b);
        settle(&ctx, &mut state, &mut session, board, &pad_b);
        let expected = session.execute(design_rules::EXPLAIN, &json!({"board": board, "object": pad_b, "mode": "live"})).unwrap();
        assert_eq!(state.cached_response().expect("the worker recovered"), &expected);
        assert_eq!(state.worker.as_ref().unwrap().stats(), (2, 1, 0));
    }
}
