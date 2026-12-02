//! Resumable, indexed batch planner for `pcb.edit_teardrops`.
//!
//! Runs bounded work units over one immutable board snapshot: incremental JSON batch parsing,
//! footprint land projection, contact island construction, per-layer R*-tree indexing of base
//! copper plus retained/accepted teardrops, and O(log N) resumable clearance/edge checks.
//! Dropping the planner at any point never mutates the session, snapshot, revision, or history.

use super::{
    Intent, Record, Site,
    command::{check_edge, parse_record, validate_edits_header},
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
        track::{Copper, IslandBuilder, Land, lands_from_footprints},
        view::BoardView,
        work::Source,
    },
    nets::NetAddress,
};
use serde_json::Value;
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
        add_next: usize,
        junction_next: usize,
        edits: Vec<Edit>,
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
            stage: Stage::Parse { remove_next: 0, add_next: 0, junction_next: 0, edits: Vec::new() },
            completed: 0,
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

    /// Advances the teardrop edit planner by one bounded unit across parse, preflight, indexing, and clearance checks.
    fn unit(&mut self) -> Result<Option<EditPlanOutcome>, CommandError> {
        let snapshot = Arc::clone(&self.source.snapshot);
        let board = snapshot.board_view(self.source.target).ok_or_else(|| CommandError::NotFound("board is unavailable".into()))?;
        match &mut self.stage {
            Stage::Parse { remove_next, add_next, junction_next, edits } => {
                let raw = &self.params["edits"];
                if *remove_next == 0 && *add_next == 0 && *junction_next == 0 {
                    validate_edits_header(raw)?;
                }
                let object = raw.as_object().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let remove_values = object.get("remove").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let add_values = object.get("add").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                let junction_values = object.get("add_junctions").and_then(Value::as_array);
                let junction_len = junction_values.map_or(0, Vec::len);

                if *remove_next < remove_values.len() {
                    let end = (*remove_next + PARSE_CHUNK).min(remove_values.len());
                    for value in &remove_values[*remove_next..end] {
                        let id: Uuid = serde_json::from_value(value.clone()).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
                        edits.push(Edit::Remove(id));
                    }
                    *remove_next = end;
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

                let edits = std::mem::take(edits);
                self.prepare_batch(board, &edits)?;
                if self.proposals.is_empty() {
                    return Ok(Some(self.finish(board)));
                }
                board.require_no_arcs().map_err(CommandError::Unavailable)?;
                // Verify rule/setup availability consistently with the base clearance query.
                let _ = board.resolve_rules(&serde_json::json!({}))?;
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
                    unreachable!();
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
                    unreachable!();
                };
                let (_, merged) = builder.finish(&lands, board.tracks(), board.vias());
                self.geometry = Some(BoardGeometry::from_contacts(board, lands, copper, members, merged));
                self.stage = Stage::CheckProposals;
                Ok(None)
            }
            Stage::IndexBase { indexed, assigned } => {
                let geometry = self.geometry.as_ref().ok_or_else(|| CommandError::Unavailable("missing teardrop clearance geometry".into()))?;
                if let Some(item) = geometry.items.get(*indexed) {
                    self.index.insert(&item.contour, &item.layers, *indexed);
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

    /// Validate batch identities, removals, sites, and caps identically to `edit::plan`.
    fn prepare_batch(&mut self, board: BoardView<'_>, edits: &[Edit]) -> Result<(), CommandError> {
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
        if retained.len() + proposals.len() > edit::MAX_INTENTS {
            return Err(invalid_plan(edit::Error::<()>::TooManyIntents));
        }
        for &intent in &proposals {
            remember_site(&mut sites, intent)?;
        }
        if sites.iter().filter(|site| matches!(site, Site::Junction(..))).take(edit::MAX_JUNCTIONS + 1).count() > edit::MAX_JUNCTIONS {
            return Err(invalid_plan(edit::Error::<()>::TooManyIntents));
        }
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
                    return Ok(Some(self.finish(board)));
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
        let search = Search::new(&self.index, &addition.copper.contour, addition.copper.layer, self.clearance as f64);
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
                let required_nm = self.rules.as_ref().map_or(probe.clearance, |rules| probe.clearance.max(rules.clearance(&item.intended_nets)));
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
                if !same_net && gap < required_nm as f64 && probe.spacing.is_none() {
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
    fn finish(&mut self, board: BoardView<'_>) -> EditPlanOutcome {
        let diff = Plan {
            board: self.source.target,
            added: std::mem::take(&mut self.added),
            removed: std::mem::take(&mut self.removed),
            rejected: std::mem::take(&mut self.rejected),
        };
        let removed: Vec<Record> = diff.removed.iter().map(|intent| intent.record).collect();
        let added: Vec<Record> = diff.added.iter().map(|addition| addition.intent.record).collect();
        let report_body = super::command::report(self.source.target, &diff, &added, &removed, self.dry_run);
        let next_project = if !added.is_empty() || !removed.is_empty() {
            let mut next = (*self.source.snapshot).clone();
            let mut records: BTreeMap<_, _> = board.teardrops().iter().map(|&record| (record.id, record)).collect();
            for record in removed {
                records.remove(&record.id);
            }
            records.extend(added.into_iter().map(|record| (record.id, record)));
            Arc::make_mut(&mut next.board).teardrops = records.into_values().collect();
            Some(next)
        } else {
            None
        };
        let report = serde_json::json!({"revision": self.source.revision(), "teardrops": report_body});
        EditPlanOutcome { report, next_project, dry_run: self.dry_run }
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
