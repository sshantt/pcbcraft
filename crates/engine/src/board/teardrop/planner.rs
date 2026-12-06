//! Resumable, indexed batch planner for `pcb.edit_teardrops`.
//!
//! Runs bounded work units over one immutable board snapshot: incremental JSON batch parsing,
//! footprint land projection, contact island construction, scoped width-change discovery,
//! per-layer R*-tree indexing of base copper plus retained/accepted teardrops, and O(log N)
//! resumable clearance/edge checks. Dropping the planner at any point never mutates the session,
//! snapshot, revision, or history.

use super::{
    Error as ShapeError, Intent, Length, Parameters, Record, Site, WidthChange, WidthChangeBasis,
    command::{WidthAdd, WidthScope, check_edge, discovered_taper_id, parse_record, parse_width_add, parse_width_scope, validate_edits_header},
    edit::{self, Addition, Edit, Plan, Refusal, Rejected, Rule, RuleBlock},
    spatial::{Hit, Index, Search},
};
use crate::{
    CommandError, Project,
    board::{
        class_rules::NetRules,
        clearance::BoardGeometry,
        drc::Outline,
        geometry::Contour,
        track::{Copper, IslandBuilder, Land, lands_from_footprints, protect_locked},
        view::BoardView,
        work::Source,
    },
    nets::NetAddress,
    schematic::Point,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

const PARSE_CHUNK: usize = 16;
const LAND_CHUNK: usize = 32;
const PROBE_BUDGET: usize = 16;
const EDITS_ERROR: &str = "`edits` must contain bounded add and remove lists with valid teardrop dimensions";

/// Work counters for verifying indexed pruning and bounded incremental progress in tests.
#[cfg(test)]
#[derive(Default, Clone, Copy, Debug)]
pub(super) struct EditWork {
    pub indexed: usize,
    pub visited: usize,
    pub checked: usize,
    pub accepted: usize,
    pub rejected: usize,
}

#[cfg(test)]
thread_local! { static EDIT_WORK: std::cell::RefCell<EditWork> = Default::default(); }

#[cfg(test)]
pub(super) fn take_edit_work() -> EditWork {
    EDIT_WORK.with(|work| work.take())
}

/// Completed teardrop edit diff and derived project (if any records changed).
pub(in crate::board) struct EditPlanOutcome {
    pub report: Value,
    pub next_project: Option<Project>,
    pub dry_run: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ObstacleKey {
    Base(usize),
    Staged(Uuid),
}

struct Staged {
    id: Uuid,
    source: usize,
    island: usize,
    layer: Uuid,
    contour: Contour,
}

struct Probe {
    intent: Intent,
    copper: super::Derived,
    source: usize,
    island: usize,
    search: Option<Search>,
    contacted: BTreeSet<usize>,
    members: Vec<usize>,
    clearance: i64,
    // Deterministic ordering matching Overlay: base copper in geometry order, then staged teardrops
    // in ascending intent UUID order, independent of spatial tree traversal order.
    obstacles: BTreeMap<ObstacleKey, (usize, f64)>,
    spacing: Option<RuleBlock>,
}

enum Stage {
    Parse {
        remove_next: usize,
        width_remove_next: usize,
        add_next: usize,
        junction_next: usize,
        width_add_next: usize,
        edits: Vec<Edit>,
        width_adds: Vec<WidthAdd>,
    },
    ProjectLands {
        next: usize,
        lands: Vec<Land>,
    },
    Contacts {
        lands: Vec<Land>,
        builder: IslandBuilder,
    },
    PadContacts {
        lands: Vec<Land>,
        copper: Copper,
        members: Vec<Vec<usize>>,
        builder: IslandBuilder,
    },
    DiscoverWidthChanges,
    IndexBase {
        indexed: usize,
        assigned: Vec<NetAddress>,
    },
    IndexRetained {
        next: usize,
    },
    CheckProposals,
}

/// Bounded resumable planner for `pcb.edit_teardrops`.
pub(in crate::board) struct EditPlanner {
    source: Source,
    params: Arc<Value>,
    dry_run: bool,
    stage: Stage,
    completed: usize,
    pending_edits: Vec<Edit>,
    pending_width_adds: Vec<WidthAdd>,
    width_scope: Option<WidthScope>,
    width_auto_regen: Option<bool>,
    width_requested: bool,
    width_updated: BTreeSet<Uuid>,
    width_locked: BTreeSet<Uuid>,
    width_skipped: Vec<Value>,
    add_count: usize,
    junction_count: usize,
    retained: Vec<Intent>,
    removed: Vec<Intent>,
    proposals: Vec<Intent>,
    proposal_next: usize,
    pending_valid: Option<Addition>,
    geometry: Option<BoardGeometry>,
    index: Index,
    index_ready: bool,
    staged: Vec<Staged>,
    rules: Option<NetRules>,
    outline: Option<Outline>,
    clearance: i64,
    margin: i64,
    probe: Option<Probe>,
    added: Vec<Addition>,
    rejected: Vec<Rejected>,
}

impl EditPlanner {
    /// Start without walking the board or parsing individual records.
    pub(in crate::board) fn new(source: Source, params: Arc<Value>) -> Self {
        let dry_run = params["dry_run"].as_bool().unwrap_or(false);
        let clearance = source.effective.values.clearance_nm;
        Self {
            source,
            params,
            dry_run,
            stage: Stage::Parse {
                remove_next: 0,
                width_remove_next: 0,
                add_next: 0,
                junction_next: 0,
                width_add_next: 0,
                edits: Vec::new(),
                width_adds: Vec::new(),
            },
            completed: 0,
            pending_edits: Vec::new(),
            pending_width_adds: Vec::new(),
            width_scope: None,
            width_auto_regen: None,
            width_requested: false,
            width_updated: BTreeSet::new(),
            width_locked: BTreeSet::new(),
            width_skipped: Vec::new(),
            add_count: 0,
            junction_count: 0,
            retained: Vec::new(),
            removed: Vec::new(),
            proposals: Vec::new(),
            proposal_next: 0,
            pending_valid: None,
            geometry: None,
            index: Index::new(),
            index_ready: false,
            staged: Vec::new(),
            rules: None,
            outline: None,
            clearance,
            margin: clearance,
            probe: None,
            added: Vec::new(),
            rejected: Vec::new(),
        }
    }

    /// Monotone progress counter for host status reporting.
    pub(in crate::board) fn completed(&self) -> usize {
        self.completed
    }

    /// Advance bounded work units. Returns `None` while still in progress, or `Some(Result)` once finished.
    pub(in crate::board) fn step(&mut self, budget: usize) -> Option<Result<EditPlanOutcome, CommandError>> {
        for _ in 0..budget {
            match self.unit() {
                Ok(Some(outcome)) => return Some(Ok(outcome)),
                Ok(None) => self.completed = self.completed.saturating_add(1),
                Err(error) => return Some(Err(error)),
            }
        }
        None
    }

    /// Advances the teardrop edit planner by one bounded unit across parse, discovery, preflight,
    /// indexing, and clearance checks.
    fn unit(&mut self) -> Result<Option<EditPlanOutcome>, CommandError> {
        let snapshot = Arc::clone(&self.source.snapshot);
        let board = snapshot.board_view(self.source.target).ok_or_else(|| CommandError::NotFound("board is unavailable".into()))?;
        match &mut self.stage {
            Stage::Parse { remove_next, width_remove_next, add_next, junction_next, width_add_next, edits, width_adds } => {
                let raw = &self.params["edits"];
                if *remove_next == 0 && *width_remove_next == 0 && *add_next == 0 && *junction_next == 0 && *width_add_next == 0 {
                    validate_edits_header(raw)?;
                }
                let object = raw.as_object().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let remove_values = object.get("remove").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let width_remove_values = object.get("remove_width_changes").and_then(Value::as_array);
                let width_remove_len = width_remove_values.map_or(0, Vec::len);
                let add_values = object.get("add").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let junction_values = object.get("add_junctions").and_then(Value::as_array);
                let junction_len = junction_values.map_or(0, Vec::len);
                let width_add_values = object.get("add_width_changes").and_then(Value::as_array);
                let width_add_len = width_add_values.map_or(0, Vec::len);

                if *remove_next < remove_values.len() {
                    let end = (*remove_next + PARSE_CHUNK).min(remove_values.len());
                    for value in &remove_values[*remove_next..end] {
                        let id: Uuid = serde_json::from_value(value.clone()).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                        edits.push(Edit::Remove(id));
                    }
                    *remove_next = end;
                    return Ok(None);
                }
                if *width_remove_next < width_remove_len {
                    let values = width_remove_values.ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                    let end = (*width_remove_next + PARSE_CHUNK).min(width_remove_len);
                    for value in &values[*width_remove_next..end] {
                        let id: Uuid = serde_json::from_value(value.clone()).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                        let is_width_change = board
                            .teardrops()
                            .binary_search_by_key(&id, |record| record.id)
                            .ok()
                            .is_some_and(|i| board.teardrops()[i].width_change.is_some());
                        if !is_width_change {
                            return Err(CommandError::InvalidParams(format!("{id} is not a width-change taper")));
                        }
                        edits.push(Edit::Remove(id));
                    }
                    *width_remove_next = end;
                    return Ok(None);
                }
                if *add_next < add_values.len() {
                    let end = (*add_next + PARSE_CHUNK).min(add_values.len());
                    for value in &add_values[*add_next..end] {
                        let record = parse_record(value, false)?;
                        check_copper_id(board, record.id)?;
                        edits.push(Edit::Add(record.on(self.source.target)));
                    }
                    *add_next = end;
                    return Ok(None);
                }
                if *junction_next < junction_len {
                    let values = junction_values.ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                    let end = (*junction_next + PARSE_CHUNK).min(junction_len);
                    for value in &values[*junction_next..end] {
                        let record = parse_record(value, true)?;
                        check_copper_id(board, record.id)?;
                        edits.push(Edit::Add(record.on(self.source.target)));
                    }
                    *junction_next = end;
                    return Ok(None);
                }
                if *width_add_next < width_add_len {
                    let values = width_add_values.ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                    let end = (*width_add_next + PARSE_CHUNK).min(width_add_len);
                    for value in &values[*width_add_next..end] {
                        let request = parse_width_add(value)?;
                        check_copper_id(board, request.id)?;
                        width_adds.push(request);
                    }
                    *width_add_next = end;
                    return Ok(None);
                }

                let scope = object.get("width_change_scope").map(parse_width_scope).transpose()?;
                let auto_regen = object.get("width_change_auto_regen").and_then(Value::as_bool);
                let edits = std::mem::take(edits);
                let width_adds = std::mem::take(width_adds);
                self.add_count = add_values.len();
                self.junction_count = junction_len;
                self.width_auto_regen = auto_regen;
                self.width_requested = !width_adds.is_empty() || scope.is_some() || width_remove_len > 0 || auto_regen.is_some();

                if let Some(scope) = scope {
                    board.require_no_arcs().map_err(CommandError::Unavailable)?;
                    let _ = board.resolve_rules(&json!({}))?;
                    self.pending_edits = edits;
                    self.pending_width_adds = width_adds;
                    self.width_scope = Some(scope);
                    self.stage = Stage::ProjectLands { next: 0, lands: Vec::new() };
                    return Ok(None);
                }

                self.prepare_batch(board, &edits, &width_adds)?;
                if self.proposals.is_empty() {
                    return Ok(Some(self.finish(board)?));
                }
                board.require_no_arcs().map_err(CommandError::Unavailable)?;
                // Verify rule/setup availability consistently with the base clearance query.
                let _ = board.resolve_rules(&json!({}))?;
                self.stage = Stage::ProjectLands { next: 0, lands: Vec::new() };
                Ok(None)
            }
            Stage::ProjectLands { next, lands } => {
                lands.extend(lands_from_footprints(board.footprints_range(*next, LAND_CHUNK)));
                *next = next.saturating_add(LAND_CHUNK);
                if *next < self.source.snapshot.board.footprints.len() {
                    return Ok(None);
                }
                let lands = std::mem::take(lands);
                let builder = IslandBuilder::new(&lands, board.tracks(), board.vias());
                self.stage = Stage::Contacts { lands, builder };
                Ok(None)
            }
            Stage::Contacts { lands: _, builder } => {
                if !builder.step(1) {
                    return Ok(None);
                }
                let Stage::Contacts { lands, builder } = std::mem::replace(&mut self.stage, Stage::CheckProposals) else {
                    return Ok(None);
                };
                let (copper, members) = builder.finish(&lands, board.tracks(), board.vias());
                let pad_builder = IslandBuilder::pad_contacts(&lands, board.tracks(), board.vias(), &members);
                self.stage = Stage::PadContacts { lands, copper, members, builder: pad_builder };
                Ok(None)
            }
            Stage::PadContacts { lands, builder, .. } => {
                if !builder.step_pads(lands.len(), 1) {
                    return Ok(None);
                }
                let Stage::PadContacts { lands, copper, members, builder } = std::mem::replace(&mut self.stage, Stage::CheckProposals) else {
                    return Ok(None);
                };
                let (_, merged) = builder.finish(&lands, board.tracks(), board.vias());
                self.geometry = Some(BoardGeometry::from_contacts(board, lands, copper, members, merged));
                self.stage = if self.width_scope.is_some() { Stage::DiscoverWidthChanges } else { Stage::CheckProposals };
                Ok(None)
            }
            Stage::DiscoverWidthChanges => {
                let scope = self.width_scope.take().ok_or_else(|| CommandError::Unavailable("missing width-change discovery scope".into()))?;
                let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
                let discovered = discover_width_changes(scope, board, geometry)?;
                let mut width_adds = std::mem::take(&mut self.pending_width_adds);
                width_adds.extend(discovered);
                if self.add_count.saturating_add(self.junction_count).saturating_add(width_adds.len()) > edit::MAX_INTENTS {
                    return Err(CommandError::CapExceeded("too many teardrop edits".into()));
                }
                let edits = std::mem::take(&mut self.pending_edits);
                self.prepare_batch(board, &edits, &width_adds)?;
                if self.proposals.is_empty() {
                    return Ok(Some(self.finish(board)?));
                }
                self.stage = Stage::CheckProposals;
                Ok(None)
            }
            Stage::IndexBase { indexed, assigned } => {
                let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
                if let Some(item) = geometry.items.get(*indexed) {
                    self.index.insert(&item.contour, &item.layers, *indexed);
                    self.margin = self.margin.max(item.local_clearance_nm);
                    let via_offset = geometry.lands.len() + board.tracks().len();
                    if let Some(address) = indexed.checked_sub(via_offset).and_then(|i| board.vias().get(i)).and_then(|via| via.net_assignment) {
                        assigned.push(address);
                    }
                    *indexed += 1;
                    #[cfg(test)]
                    EDIT_WORK.with_borrow_mut(|work| work.indexed += 1);
                    return Ok(None);
                }
                let via_assignments = std::mem::take(assigned);
                self.rules = NetRules::with_via_assignments(board, self.source.effective.clone(), via_assignments.into_iter())?;
                if let Some(rules) = &self.rules {
                    self.clearance = rules.max_clearance();
                    self.margin = self.margin.max(self.clearance);
                }
                let outline = board.outline_edges();
                if outline.polygons.is_empty() {
                    return Err(CommandError::Unavailable("teardrops require a closed Board Outline".into()));
                }
                self.outline = Some(outline);
                self.stage = Stage::IndexRetained { next: 0 };
                Ok(None)
            }
            Stage::IndexRetained { next } => {
                let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
                if let Some(&intent) = self.retained.get(*next) {
                    let copper = intent
                        .derive(board)
                        .map_err(|error| CommandError::Unavailable(format!("cannot check retained teardrop {}: {error:?}", intent.record.id)))?;
                    let source = track_source(geometry, board, intent.record.track)?;
                    let island = geometry.items.get(source).ok_or_else(|| CommandError::Unavailable("missing teardrop clearance source".into()))?.island;
                    let position = geometry.items.len() + self.staged.len();
                    self.index.insert(&copper.contour, std::slice::from_ref(&copper.layer), position);
                    self.staged.push(Staged { id: intent.record.id, source, island, layer: copper.layer, contour: copper.contour });
                    *next += 1;
                    #[cfg(test)]
                    EDIT_WORK.with_borrow_mut(|work| work.indexed += 1);
                    return Ok(None);
                }
                self.index_ready = true;
                self.stage = Stage::CheckProposals;
                Ok(None)
            }
            Stage::CheckProposals => self.step_proposals(board),
        }
    }

    /// Validate batch identities, removals, width-change toggles/requests, sites, and caps.
    fn prepare_batch(&mut self, board: BoardView<'_>, edits: &[Edit], width_adds: &[WidthAdd]) -> Result<(), CommandError> {
        let current = board.teardrops();
        if current.len() > edit::MAX_INTENTS || edits.len() > 2 * edit::MAX_INTENTS {
            return Err(invalid_plan(edit::Error::<()>::TooManyIntents));
        }
        let mut retained = BTreeMap::new();
        let mut sites = BTreeSet::new();
        for &record in current {
            let intent = record.on(self.source.target);
            check_address(self.source.target, intent)?;
            if retained.insert(record.id, intent).is_some() {
                return Err(invalid_plan(edit::Error::<()>::DuplicateId(record.id)));
            }
            remember_site(&mut sites, intent)?;
        }
        let mut requests = BTreeMap::new();
        for &edit in edits {
            let id = match edit {
                Edit::Add(intent) => {
                    check_address(self.source.target, intent)?;
                    if retained.contains_key(&intent.record.id) {
                        return Err(invalid_plan(edit::Error::<()>::DuplicateId(intent.record.id)));
                    }
                    intent.record.id
                }
                Edit::Remove(id) => id,
            };
            if id.is_nil() {
                return Err(invalid_plan(edit::Error::<()>::InvalidIdentity));
            }
            if requests.insert(id, edit).is_some() {
                return Err(invalid_plan(edit::Error::<()>::DuplicateId(id)));
            }
        }
        let mut removed = Vec::new();
        let mut proposals = Vec::new();
        for (id, edit) in requests {
            match edit {
                Edit::Remove(_) => {
                    let intent = retained.remove(&id).ok_or_else(|| invalid_plan(edit::Error::<()>::MissingRemoval(id)))?;
                    let site = intent.record.site().map_err(|_| invalid_plan(edit::Error::<()>::InvalidIdentity))?;
                    sites.remove(&site);
                    removed.push(intent);
                }
                Edit::Add(intent) => proposals.push(intent),
            }
        }

        // Toggle auto-regeneration on retained width-change tapers before checking new proposals.
        let mut locked_vias: Option<BTreeMap<(i64, i64), Vec<Uuid>>> = None;
        if let Some(enabled) = self.width_auto_regen {
            let mut to_update = Vec::new();
            for (&id, &intent) in &retained {
                if let Some(mut width) = intent.record.width_change
                    && enabled == width.fixed.is_some()
                {
                    let (a, b) = intent
                        .record
                        .width_change_tracks(board)
                        .map_err(|error| CommandError::InvalidParams(format!("invalid width-change source: {error:?}")))?;
                    let vias_index = locked_vias.get_or_insert_with(|| index_locked_vias(board));
                    let joint = [a.start, a.end].into_iter().find(|point| *point == b.start || *point == b.end);
                    let via_locked = joint.and_then(|point| vias_index.get(&point_key(point))).is_some();
                    if a.locked || b.locked || via_locked {
                        return Err(CommandError::InvalidParams("unlock source tracks and joint vias before changing taper regeneration".into()));
                    }
                    width.fixed = if enabled {
                        None
                    } else {
                        Some(
                            WidthChangeBasis::from_tracks(a, b)
                                .map_err(|error| CommandError::InvalidParams(format!("invalid width-change joint: {error:?}")))?,
                        )
                    };
                    to_update.push((id, Record { width_change: Some(width), ..intent.record }.on(self.source.target)));
                }
            }
            for (id, updated) in to_update {
                if let Some(old) = retained.remove(&id) {
                    let site = old.record.site().map_err(|_| invalid_plan(edit::Error::<()>::InvalidIdentity))?;
                    sites.remove(&site);
                }
                self.width_updated.insert(id);
                proposals.push(updated);
            }
        }

        // Validate site uniqueness for explicit via, T-junction, and auto-regen-updated proposals first.
        for &intent in &proposals {
            remember_site(&mut sites, intent)?;
        }

        // Resolve width-change proposals using O(log R) indexed joint and locked-via lookups.
        if !width_adds.is_empty() {
            let auto_regen = self.width_auto_regen.unwrap_or(true);
            let vias_index = locked_vias.get_or_insert_with(|| index_locked_vias(board));
            let occupied_joints = index_occupied_track_joints(board, retained.values().chain(proposals.iter()));
            let mut proposal_ids: BTreeSet<Uuid> = proposals.iter().map(|intent| intent.record.id).collect();
            let removed_ids: BTreeSet<Uuid> = removed.iter().map(|intent| intent.record.id).collect();
            for &request in width_adds {
                let pair = [request.track.min(request.other_track), request.track.max(request.other_track)];
                let proposed = resolve_width_add(
                    board,
                    request,
                    auto_regen,
                    &sites,
                    &occupied_joints,
                    vias_index,
                    &mut self.width_locked,
                );
                match proposed {
                    Ok((record, site)) => {
                        if record.id.is_nil() {
                            return Err(invalid_plan(edit::Error::<()>::InvalidIdentity));
                        }
                        if !proposal_ids.insert(record.id) || retained.contains_key(&record.id) || removed_ids.contains(&record.id) {
                            return Err(CommandError::InvalidParams("width-change taper needs a fresh unique identity".into()));
                        }
                        check_copper_id(board, record.id)?;
                        sites.insert(site);
                        proposals.push(record.on(self.source.target));
                    }
                    Err(reason) => {
                        self.width_skipped.push(json!({"id": request.id, "tracks": pair, "reason": reason}));
                    }
                }
            }
        }

        if retained.len() + proposals.len() > edit::MAX_INTENTS {
            return Err(invalid_plan(edit::Error::<()>::TooManyIntents));
        }
        if sites.iter().filter(|site| matches!(site, Site::Junction(..))).take(edit::MAX_JUNCTIONS + 1).count() > edit::MAX_JUNCTIONS {
            return Err(invalid_plan(edit::Error::<()>::TooManyIntents));
        }
        proposals.sort_by_key(|intent| intent.record.id);
        self.retained = retained.into_values().collect();
        self.removed = removed;
        self.proposals = proposals;
        Ok(())
    }

    /// Derive the next proposal or run one bounded probe batch against the spatial index.
    fn step_proposals(&mut self, board: BoardView<'_>) -> Result<Option<EditPlanOutcome>, CommandError> {
        if let Some(mut probe) = self.probe.take() {
            match self.probe_unit(board, &mut probe)? {
                ProbeOutcome::Pending => {
                    self.probe = Some(probe);
                }
                ProbeOutcome::Blocked(block) => {
                    self.rejected.push(Rejected { intent: probe.intent, reason: Refusal::Rule(block) });
                    self.proposal_next += 1;
                    #[cfg(test)]
                    EDIT_WORK.with_borrow_mut(|work| work.rejected += 1);
                }
                ProbeOutcome::Clear => {
                    let outline = self.outline.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop board outline".into()))?;
                    let policy = self.rules.as_ref().map(|rules| rules.resolve(&self.source.snapshot, &probe.members)).transpose()?.flatten();
                    if let Some(block) = check_edge(board, outline, &probe.copper.contour, policy.as_ref())? {
                        self.rejected.push(Rejected { intent: probe.intent, reason: Refusal::Rule(block) });
                        #[cfg(test)]
                        EDIT_WORK.with_borrow_mut(|work| work.rejected += 1);
                    } else {
                        let geometry =
                            self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
                        let position = geometry.items.len() + self.staged.len();
                        self.index.insert(&probe.copper.contour, std::slice::from_ref(&probe.copper.layer), position);
                        self.staged.push(Staged {
                            id: probe.intent.record.id,
                            source: probe.source,
                            island: probe.island,
                            layer: probe.copper.layer,
                            contour: probe.copper.contour.clone(),
                        });
                        self.added.push(Addition { intent: probe.intent, copper: probe.copper });
                        #[cfg(test)]
                        EDIT_WORK.with_borrow_mut(|work| work.accepted += 1);
                    }
                    self.proposal_next += 1;
                }
            }
            return Ok(None);
        }

        let addition = match self.pending_valid.take() {
            Some(addition) => addition,
            None => {
                let Some(&intent) = self.proposals.get(self.proposal_next) else {
                    return Ok(Some(self.finish(board)?));
                };
                match intent.derive(board) {
                    Err(reason) => {
                        self.rejected.push(Rejected { intent, reason: Refusal::Shape(reason) });
                        self.proposal_next += 1;
                        #[cfg(test)]
                        EDIT_WORK.with_borrow_mut(|work| work.rejected += 1);
                        return Ok(None);
                    }
                    Ok(copper) => Addition { intent, copper },
                }
            }
        };

        if !self.index_ready {
            // Defer base-geometry indexing and closed-outline refusal until the first proposal
            // passes shape derivation, matching `edit::plan` semantics.
            self.pending_valid = Some(addition);
            self.stage = Stage::IndexBase { indexed: 0, assigned: Vec::new() };
            return Ok(None);
        }

        let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
        let source = track_source(geometry, board, addition.intent.record.track)?;
        let item = geometry.items.get(source).ok_or_else(|| CommandError::Unavailable("missing teardrop clearance source".into()))?;
        if let Some(width) = addition.intent.record.width_change {
            let peer_source = track_source(geometry, board, width.other_track)?;
            let peer = geometry.items.get(peer_source);
            if !peer.is_some_and(|peer| {
                item.intended_nets.len() <= 1
                    && peer.intended_nets == item.intended_nets
                    && (width.fixed.is_some() || peer.island == item.island)
            }) {
                self.rejected.push(Rejected {
                    intent: addition.intent,
                    reason: Refusal::Rule(RuleBlock {
                        rule: Rule::ConflictingContact,
                        other_object: width.other_track.to_string(),
                        required_nm: 0,
                        actual_nm: 0.0,
                    }),
                });
                self.proposal_next += 1;
                #[cfg(test)]
                EDIT_WORK.with_borrow_mut(|work| work.rejected += 1);
                return Ok(None);
            }
        }
        let search = Search::new(&self.index, &addition.copper.contour, addition.copper.layer, self.margin as f64);
        self.probe = Some(Probe {
            intent: addition.intent,
            copper: addition.copper,
            source,
            island: item.island,
            search: Some(search),
            contacted: item.intended_nets.iter().copied().collect(),
            members: Vec::new(),
            clearance: self.clearance,
            obstacles: BTreeMap::new(),
            spacing: None,
        });
        Ok(None)
    }

    /// Resolves a spatial-index position back to either a base copper obstacle or a staged teardrop.
    fn obstacle(&self, position: usize) -> Result<ObstacleRef<'_>, CommandError> {
        let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
        if let Some(item) = geometry.items.get(position) {
            return Ok(ObstacleRef {
                key: ObstacleKey::Base(position),
                source: position,
                island: item.island,
                layers: &item.layers,
                contour: &item.contour,
                name: None,
            });
        }
        let staged_idx =
            position.checked_sub(geometry.items.len()).ok_or_else(|| CommandError::Unavailable("teardrop obstacle out of range".into()))?;
        let staged = self.staged.get(staged_idx).ok_or_else(|| CommandError::Unavailable("teardrop obstacle disappeared".into()))?;
        Ok(ObstacleRef {
            key: ObstacleKey::Staged(staged.id),
            source: staged.source,
            island: staged.island,
            layers: std::slice::from_ref(&staged.layer),
            contour: &staged.contour,
            name: Some(staged.id),
        })
    }

    /// Run at most `PROBE_BUDGET` spatial search steps or obstacle decisions for the active probe.
    fn probe_unit(&self, _board: BoardView<'_>, probe: &mut Probe) -> Result<ProbeOutcome, CommandError> {
        let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
        let layer = probe.copper.layer;
        for _ in 0..PROBE_BUDGET {
            if let Some(search) = &mut probe.search {
                #[cfg(test)]
                EDIT_WORK.with_borrow_mut(|work| work.visited += 1);
                match search.next(&self.index)? {
                    Hit::Pending => (),
                    Hit::Candidate(position) if position != probe.source => {
                        let obstacle = self.obstacle(position)?;
                        if obstacle.layers.contains(&layer) {
                            let item = geometry
                                .items
                                .get(obstacle.source)
                                .ok_or_else(|| CommandError::Unavailable("missing teardrop obstacle source".into()))?;
                            let gap = probe.copper.contour.gap(obstacle.contour);
                            if gap <= 0. {
                                probe.contacted.extend(item.intended_nets.iter().copied());
                            }
                            if obstacle.island != probe.island {
                                probe.obstacles.insert(obstacle.key, (position, gap));
                            }
                        }
                    }
                    Hit::Candidate(_) => (),
                    Hit::Done => {
                        probe.search = None;
                        probe.members = std::mem::take(&mut probe.contacted).into_iter().collect();
                        if let Some(rules) = &self.rules {
                            probe.clearance = rules.clearance(&probe.members);
                        }
                    }
                }
            } else if let Some((_, (position, gap))) = probe.obstacles.pop_first() {
                #[cfg(test)]
                EDIT_WORK.with_borrow_mut(|work| work.checked += 1);
                let obstacle = self.obstacle(position)?;
                let item = geometry
                    .items
                    .get(obstacle.source)
                    .ok_or_else(|| CommandError::Unavailable("missing teardrop obstacle source".into()))?;
                let spacing = geometry.spacing_memberships(obstacle.source);
                let required_nm =
                    self.rules.as_ref().map_or(probe.clearance, |rules| probe.clearance.max(rules.clearance(spacing))).max(item.local_clearance_nm);
                let block = |rule| RuleBlock {
                    rule,
                    other_object: obstacle.name.map_or_else(|| item.name.clone(), |id| id.to_string()),
                    required_nm,
                    actual_nm: gap,
                };
                if gap <= 0. {
                    return Ok(ProbeOutcome::Blocked(block(Rule::ConflictingContact)));
                }
                let same_net = probe.members.len() == 1 && probe.members == item.intended_nets;
                if !same_net
                    && probe.copper.contour.clearance_gap(obstacle.contour, gap, required_nm as f64) < required_nm as f64
                    && probe.spacing.is_none()
                {
                    probe.spacing = Some(block(Rule::CopperClearance));
                }
            } else if let Some(block) = probe.spacing.take() {
                return Ok(ProbeOutcome::Blocked(block));
            } else {
                return Ok(ProbeOutcome::Clear);
            }
        }
        Ok(ProbeOutcome::Pending)
    }

    /// Finalizes the planned teardrop diff, report JSON, and optional next project snapshot.
    fn finish(&mut self, board: BoardView<'_>) -> Result<EditPlanOutcome, CommandError> {
        if let Some(rejected) = self.rejected.iter().find(|rejected| self.width_updated.contains(&rejected.intent.record.id)) {
            return Err(CommandError::InvalidParams(format!(
                "cannot change width taper {}: {:?}",
                rejected.intent.record.id, rejected.reason
            )));
        }
        let diff = Plan {
            board: self.source.target,
            added: std::mem::take(&mut self.added),
            removed: std::mem::take(&mut self.removed),
            rejected: std::mem::take(&mut self.rejected),
        };
        let removed: Vec<Record> = diff.removed.iter().map(|intent| intent.record).collect();
        let added: Vec<Record> = diff.added.iter().map(|addition| addition.intent.record).collect();
        let mut records: BTreeMap<_, _> = board.teardrops().iter().map(|&record| (record.id, record)).collect();
        for record in &removed {
            records.remove(&record.id);
        }
        records.extend(added.iter().map(|&record| (record.id, record)));
        let has_width_report = self.width_requested
            || !self.width_skipped.is_empty()
            || !self.width_updated.is_empty()
            || records.values().any(|record| record.width_change.is_some())
            || removed.iter().any(|record| record.width_change.is_some());
        let mut report_body = super::command::report(self.source.target, &diff, &added, &removed, self.dry_run);
        if has_width_report {
            let stale: Vec<_> = records.values().filter(|record| record.width_change_is_stale(board)).map(|record| record.id).collect();
            report_body["width_changes"] = json!({
                "skipped": std::mem::take(&mut self.width_skipped),
                "locked": {"count": self.width_locked.len(), "ids": std::mem::take(&mut self.width_locked)},
                "stale": stale,
            });
        }
        let next_project = if !added.is_empty() || !removed.is_empty() {
            let mut next = (*self.source.snapshot).clone();
            Arc::make_mut(&mut next.board).teardrops = records.into_values().collect();
            protect_locked(&self.source.snapshot, &next)?;
            Some(next)
        } else {
            None
        };
        let report = json!({"revision": self.source.revision(), "teardrops": report_body});
        Ok(EditPlanOutcome { report, next_project, dry_run: self.dry_run })
    }
}

enum ProbeOutcome {
    Pending,
    Blocked(RuleBlock),
    Clear,
}

struct ObstacleRef<'a> {
    key: ObstacleKey,
    source: usize,
    island: usize,
    layers: &'a [Uuid],
    contour: &'a Contour,
    name: Option<Uuid>,
}

/// Discover unambiguous end-to-end width-change joints across the board or selected intended nets.
fn discover_width_changes(scope: WidthScope, board: BoardView<'_>, geometry: &BoardGeometry) -> Result<Vec<WidthAdd>, CommandError> {
    let (selection, shape) = match scope {
        WidthScope::Board { shape } => (None, shape),
        WidthScope::Nets { nets, shape } => {
            if nets.is_empty() || nets.len() > edit::MAX_INTENTS {
                return Err(CommandError::InvalidParams("select a bounded, nonempty set of nets".into()));
            }
            (Some(nets), shape)
        }
    };
    let tracks = board.tracks();
    let track_offset = geometry.lands.len();
    let mut members = BTreeMap::new();
    let mut eligible = Vec::new();
    if let Some(nets) = &selection {
        eligible.resize(tracks.len(), false);
        for (i, item) in geometry.items[track_offset..track_offset + tracks.len()].iter().enumerate() {
            if let [index] = item.intended_nets.as_slice() {
                let selected = *members.entry(*index).or_insert_with(|| {
                    board
                        .project()
                        .net_class_target_for_board_membership(*index)
                        .is_ok_and(|target| target.is_some_and(|target| nets.contains(&target)))
                });
                eligible[i] = selected;
            }
        }
    }
    let mut joints: BTreeMap<(Uuid, i64, i64), Vec<usize>> = BTreeMap::new();
    for (i, track) in tracks.iter().enumerate() {
        for point in [track.start, track.end] {
            // A width change is an unambiguous pair, not a branch with three or more ends.
            let at = joints.entry((track.layer, point.x_nm, point.y_nm)).or_default();
            if at.len() < 3 {
                at.push(i);
            }
        }
    }
    let mut out = Vec::new();
    for pair in joints.into_values() {
        if let [i, j] = pair.as_slice() {
            if selection.is_some() && (!eligible[*i] || !eligible[*j]) {
                continue;
            }
            let (a, b) = (&tracks[*i], &tracks[*j]);
            if a.width_nm != b.width_nm {
                if out.len() == edit::MAX_INTENTS {
                    return Err(CommandError::CapExceeded("too many width changes in selected scope".into()));
                }
                let id = discovered_taper_id(board.target.board, a.id, b.id);
                out.push(WidthAdd { id, track: a.id, other_track: b.id, length_nm: None, shape });
            }
        }
    }
    Ok(out)
}

fn point_key(point: Point) -> (i64, i64) {
    (point.x_nm, point.y_nm)
}

/// Index all locked vias by coordinate once per batch for O(log V) locked-copper checks.
fn index_locked_vias(board: BoardView<'_>) -> BTreeMap<(i64, i64), Vec<Uuid>> {
    let mut map: BTreeMap<(i64, i64), Vec<Uuid>> = BTreeMap::new();
    for via in board.vias() {
        if via.locked {
            map.entry(point_key(via.at)).or_default().push(via.id);
        }
    }
    map
}

/// Index `(track_id, joint_point)` for every retained or proposed via and T-junction teardrop
/// once per batch so existing-joint checks stay O(log R) instead of O(R) per proposal.
fn index_occupied_track_joints<'a>(board: BoardView<'_>, intents: impl Iterator<Item = &'a Intent>) -> BTreeSet<(Uuid, (i64, i64))> {
    let mut occupied = BTreeSet::new();
    let tracks = board.tracks();
    let vias = board.vias();
    for intent in intents {
        let record = intent.record;
        if let Some(via_id) = record.via {
            if let Ok(idx) = vias.binary_search_by_key(&via_id, |via| via.id) {
                occupied.insert((record.track, point_key(vias[idx].at)));
            }
        } else if let Some(host_id) = record.host_track
            && let (Ok(stem_idx), Ok(host_idx)) =
                (tracks.binary_search_by_key(&record.track, |t| t.id), tracks.binary_search_by_key(&host_id, |t| t.id))
        {
            let stem = &tracks[stem_idx];
            let host = &tracks[host_idx];
            let (lo_x, hi_x) = (host.start.x_nm.min(host.end.x_nm), host.start.x_nm.max(host.end.x_nm));
            let (lo_y, hi_y) = (host.start.y_nm.min(host.end.y_nm), host.start.y_nm.max(host.end.y_nm));
            for point in [stem.start, stem.end] {
                if (lo_x..=hi_x).contains(&point.x_nm) && (lo_y..=hi_y).contains(&point.y_nm) {
                    occupied.insert((stem.id, point_key(point)));
                    occupied.insert((host.id, point_key(point)));
                }
            }
        }
    }
    occupied
}

/// Resolve one width-change addition request against locked copper, joint geometry, and existing sites.
fn resolve_width_add(
    board: BoardView<'_>,
    request: WidthAdd,
    auto_regen: bool,
    sites: &BTreeSet<Site>,
    occupied_joints: &BTreeSet<(Uuid, (i64, i64))>,
    locked_vias: &BTreeMap<(i64, i64), Vec<Uuid>>,
    locked: &mut BTreeSet<Uuid>,
) -> Result<(Record, Site), ShapeError> {
    let mut record = Record {
        id: request.id,
        via: None,
        host_track: None,
        width_change: Some(WidthChange { other_track: request.other_track, shape: request.shape, fixed: None }),
        track: request.track,
        parameters: Parameters { length: Length::Nanometres(1), max_length_nm: None, width_pct: 100, max_width_nm: None },
    };
    let site = record.site()?;
    let (a, b) = record.width_change_tracks(board)?;
    let joint = [a.start, a.end].into_iter().find(|point| *point == b.start || *point == b.end);
    let mut locked_ids = Vec::new();
    if a.locked {
        locked_ids.push(a.id);
    }
    if b.locked {
        locked_ids.push(b.id);
    }
    if let Some(via_ids) = joint.and_then(|point| locked_vias.get(&point_key(point))) {
        locked_ids.extend(via_ids.iter().copied());
    }
    if !locked_ids.is_empty() {
        locked.extend(locked_ids);
        return Err(ShapeError::Locked);
    }
    let basis = WidthChangeBasis::from_tracks(a, b)?;
    if sites.contains(&site)
        || occupied_joints.contains(&(a.id, point_key(basis.joint)))
        || occupied_joints.contains(&(b.id, point_key(basis.joint)))
    {
        return Err(ShapeError::TeardropPresent);
    }
    record.parameters.length = Length::Nanometres(request.length_nm.unwrap_or_else(|| basis.default_length()));
    if let Some(width) = &mut record.width_change {
        width.fixed = (!auto_regen).then_some(basis);
    }
    Ok((record, site))
}

/// Rejects a new teardrop identifier that collides with an existing track or via ID.
fn check_copper_id(board: BoardView<'_>, id: Uuid) -> Result<(), CommandError> {
    if board.tracks().binary_search_by_key(&id, |track| track.id).is_ok() || board.vias().binary_search_by_key(&id, |via| via.id).is_ok() {
        return Err(CommandError::InvalidParams("teardrop identity is already used by copper".into()));
    }
    Ok(())
}

/// Maps a track ID to its source obstacle index inside the board clearance geometry.
fn track_source(geometry: &BoardGeometry, board: BoardView<'_>, id: Uuid) -> Result<usize, CommandError> {
    let track = board
        .tracks()
        .binary_search_by_key(&id, |track| track.id)
        .map_err(|_| CommandError::NotFound("teardrop track is absent from the clearance query".into()))?;
    Ok(geometry.lands.len() + track)
}

/// Verifies that a teardrop intent targets the active board and carries a non-nil UUID.
fn check_address(board: crate::board::view::BoardTarget, intent: Intent) -> Result<(), CommandError> {
    if intent.board != board {
        return Err(invalid_plan(edit::Error::<()>::WrongBoard(intent.record.id)));
    }
    if intent.record.id.is_nil() {
        return Err(invalid_plan(edit::Error::<()>::InvalidIdentity));
    }
    Ok(())
}

/// Records a teardrop's attachment site and rejects duplicate sites within the same board.
fn remember_site(sites: &mut BTreeSet<Site>, intent: Intent) -> Result<(), CommandError> {
    let site = intent.record.site().map_err(|_| invalid_plan(edit::Error::<()>::InvalidIdentity))?;
    if !sites.insert(site) {
        return Err(invalid_plan(edit::Error::<()>::DuplicateSite(site)));
    }
    Ok(())
}

fn invalid_plan(error: edit::Error<()>) -> CommandError {
    CommandError::InvalidParams(format!("invalid teardrop edit: {error:?}"))
}
