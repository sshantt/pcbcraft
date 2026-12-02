//! Width planning at fixed centerlines, using the same physical contours and rule resolution as routing.
use super::{MAX_WIDTH_NM, MIN_WIDTH_NM, RETRACE_REPORT_MAX_BYTES, Track, locks::protect_locked, merge::report_fits};
use crate::{
    CommandError, Project, Session,
    board::{
        clearance::{ClearanceQuery, ObjectKind, ObstacleId, Overlay},
        drc::Outline,
        geometry::Contour,
        view::BoardTarget,
        work::yield_unit,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};
use uuid::Uuid;

pub(crate) const MAX_SELECTION: usize = 512;
const MAX_STEPS: usize = 16;
const MAX_LAYERS: usize = 32;

/// Why a track stopped short of its next width, with the obstacle or land that blocked it.
#[derive(Clone, Debug, Serialize)]
struct Stop {
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocker: Option<String>,
}

impl Stop {
    /// Build a stop with an optional blocker name (obstacle UUID or land name).
    fn new(reason: &'static str, blocker: Option<&str>) -> Self {
        Self { reason, blocker: blocker.map(str::to_owned) }
    }
}

/// Original physical attachments that must still exist, plus the smallest joined land.
/// Mechanical openings constrain clearance but are never electrical attachments.
struct Contacts {
    sources: Vec<usize>,
    land_cap: Option<(i64, String)>,
}

impl Contacts {
    /// Record every non-mechanical copper object touching `track`'s current contour, and the
    /// narrowest joined pad or via land as the widening cap.
    fn capture(query: &ClearanceQuery, source: usize, track: &Track) -> Result<Self, CommandError> {
        let own = &query.objects()[source];
        let mut contacts = Self { sources: Vec::new(), land_cap: None };
        for other in query.candidates(&own.contour, &[track.layer])? {
            let part = &query.objects()[other];
            if other == source || part.mechanical || !own.contour.touches(&part.contour) {
                continue;
            }
            contacts.sources.push(other);
            if matches!(part.kind, ObjectKind::Pad | ObjectKind::Via) {
                let contour = &part.contour;
                let length = |a: crate::schematic::Point, b: crate::schematic::Point| ((a.x_nm - b.x_nm) as f64).hypot((a.y_nm - b.y_nm) as f64);
                let [a, b, _, d] = contour.core;
                let width_nm = (length(a, b).min(length(a, d)) + 2. * contour.radius).floor() as i64;
                if contacts.land_cap.as_ref().is_none_or(|(width, _)| width_nm < *width) {
                    contacts.land_cap = Some((width_nm, part.name.clone()));
                }
            }
        }
        contacts.sources.sort_unstable();
        Ok(contacts)
    }
}

/// Test a trial contour against the already accepted widths. At fixed centerline, increasing
/// width cannot improve spacing or outline clearance, so those checks can be binary searched.
/// Existing contacts are checked separately; a separation cannot be excused by a smaller width.
struct Probe<'a, 'q> {
    overlay: &'a Overlay<'q>,
    outline: &'a Outline,
    source: usize,
    track: &'a Track,
    edge_nm: i64,
}

impl Probe<'_, '_> {
    /// The track's capsule at `width_nm` on its fixed centerline.
    fn contour(&self, width_nm: i64) -> Contour {
        Contour::capsule(self.track.start, self.track.end, width_nm as f64 / 2.)
    }

    /// The first outline or clearance stop at `width_nm` against the current overlay, or
    /// `None` when the width is legal. Original contacts excuse touching and spacing only.
    fn clearance(&self, width_nm: i64, contacts: &Contacts) -> Result<Option<Stop>, CommandError> {
        let contour = self.contour(width_nm);
        if !self.outline.allows_copper(&contour, self.edge_nm) {
            return Ok(Some(Stop::new("outline", None)));
        }
        let checks = self.overlay.probe(&contour, &[self.track.layer], Some(ObstacleId::Source(self.source)))?;
        for check in checks.decisions {
            let Some(other) = self.overlay.object(check.obstacle) else { continue };
            let attached = matches!(check.obstacle, ObstacleId::Source(index) if contacts.sources.binary_search(&index).is_ok());
            // Do not make a new physical connection even between free copper or addressed nets
            // of the same name. Existing, lawful contacts are not spacing violations.
            if check.conflicting_nets || (!attached && check.touches) || (check.clearance_violation && !attached) {
                return Ok(Some(Stop::new("clearance", Some(&other.name))));
            }
        }
        Ok(None)
    }

    /// An `attachment` stop naming the first original contact that `width_nm` would no longer touch.
    fn retain_contacts(&self, width_nm: i64, contacts: &Contacts) -> Option<Stop> {
        let contour = self.contour(width_nm);
        contacts.sources.iter().find_map(|index| {
            self.overlay
                .object(ObstacleId::Source(*index))
                .and_then(|part| (!contour.touches(&part.contour)).then(|| Stop::new("attachment", Some(&part.name))))
        })
    }

    /// Largest legal width in `minimum..=preferred` and the stop that capped it (`None` when
    /// `preferred` fits). Refuses when even `minimum` violates clearance.
    fn largest_clear(&self, minimum: i64, preferred: i64, contacts: &Contacts) -> Result<(i64, Option<Stop>), CommandError> {
        let Some(blocker) = self.clearance(preferred, contacts)? else { return Ok((preferred, None)) };
        if self.clearance(minimum, contacts)?.is_some() {
            return Err(CommandError::InvalidParams(format!("Track {} cannot meet its minimum width without a violation.", self.track.id)));
        }
        let (mut fits, mut fails) = (minimum, preferred);
        while fails - fits > 1 {
            let width = fits + (fails - fits) / 2;
            if self.clearance(width, contacts)?.is_some() {
                fails = width;
            } else {
                fits = width;
            }
        }
        Ok((fits, Some(self.clearance(fits + 1, contacts)?.unwrap_or(blocker))))
    }
}

/// Per-copper-layer widening steps, parsed only through [`parse_widen`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Widen {
    steps_nm: BTreeMap<Uuid, Vec<i64>>,
}

/// JSON Schema of the `widen` parameter, as published in the command contract.
pub(crate) fn widen_schema() -> Value {
    json!({"type":"object","required":["steps_nm"],"additionalProperties":false,"properties":{
        "steps_nm":{"type":"object","minProperties":1,"maxProperties":MAX_LAYERS,"propertyNames":{"format":"uuid"},"additionalProperties":{
            "type":"array","minItems":1,"maxItems":MAX_STEPS,"uniqueItems":true,"items":{"type":"integer","minimum":MIN_WIDTH_NM,"maximum":MAX_WIDTH_NM}}}
    }})
}

/// Schema-level check of `tracks`: 1 to [`MAX_SELECTION`] distinct non-nil UUIDs.
/// Case-variant spellings of one UUID are rejected here so schema validation matches execution.
pub(crate) fn valid_track_ids(value: &Value) -> bool {
    let Some(ids) = value.as_array() else { return false };
    if ids.is_empty() || ids.len() > MAX_SELECTION {
        return false;
    }
    let mut seen = BTreeSet::new();
    ids.iter().all(|id| id.as_str().and_then(|s| Uuid::parse_str(s).ok()).is_some_and(|u| !u.is_nil() && seen.insert(u)))
}

/// The one strict `widen` parser shared by schema validation and execution. Only the object
/// form is accepted (serde would also take a positional array), and each raw `steps_nm` key
/// must name a distinct layer, so spellings of one UUID that differ only in case are refused
/// instead of silently collapsing.
fn parse_widen(value: &Value) -> Result<Widen, String> {
    let raw = value
        .as_object()
        .and_then(|object| object.get("steps_nm"))
        .and_then(Value::as_object)
        .ok_or("widen must be an object with a steps_nm object")?;
    let spec: Widen = serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    if spec.steps_nm.len() != raw.len() {
        return Err("widen.steps_nm names the same layer more than once".into());
    }
    let valid = (1..=MAX_LAYERS).contains(&spec.steps_nm.len())
        && spec.steps_nm.iter().all(|(layer, steps)| {
            !layer.is_nil()
                && (1..=MAX_STEPS).contains(&steps.len())
                && steps.iter().all(|w| (MIN_WIDTH_NM..=MAX_WIDTH_NM).contains(w))
                && steps.iter().collect::<BTreeSet<_>>().len() == steps.len()
        });
    if !valid {
        return Err("widen.steps_nm must contain per-layer lists of unique supported widths".into());
    }
    Ok(spec)
}

/// Schema-level check of `widen` through the shared strict parser.
pub(crate) fn valid_widen(value: &Value) -> bool {
    parse_widen(value).is_ok()
}

/// One selected segment's accepted width, rule targets, contacts and report state.
struct Row {
    track: Track,
    source: usize,
    width_nm: i64,
    preferred: i64,
    edge_nm: i64,
    contacts: Contacts,
    narrowed: Option<(i64, Stop)>,
    steps_taken_nm: Vec<i64>,
    stop: Option<Stop>,
}

impl Row {
    /// A probe of this row's centerline against `overlay`, excluding the row itself.
    fn probe<'a, 'q>(&'a self, overlay: &'a Overlay<'q>, outline: &'a Outline) -> Probe<'a, 'q> {
        Probe { overlay, outline, source: self.source, track: &self.track, edge_nm: self.edge_nm }
    }

    /// Accept `width_nm` for this row and mirror it into the shared overlay.
    fn install(&mut self, overlay: &mut Overlay<'_>, width_nm: i64) -> Result<(), CommandError> {
        if width_nm != self.width_nm {
            let contour = Contour::capsule(self.track.start, self.track.end, width_nm as f64 / 2.);
            overlay.replace(self.source, contour, vec![self.track.layer])?;
            self.width_nm = width_nm;
        }
        Ok(())
    }
}

/// Whole-track mode groups selected endpoint-connected runs on a layer. A branched run
/// has no single unambiguous track; refuse rather than widening some arms accidentally.
/// Locked segments never widen, so each is its own group and does not join its unlocked
/// neighbours: the unlocked parts of a run on either side widen as separate runs.
fn groups(rows: &[Row], whole: bool) -> Result<Vec<Vec<usize>>, CommandError> {
    if !whole {
        return Ok((0..rows.len()).map(|i| vec![i]).collect());
    }
    let mut by_end = BTreeMap::<_, Vec<usize>>::new();
    for (i, row) in rows.iter().enumerate() {
        for p in [row.track.start, row.track.end] {
            by_end.entry((row.track.layer, p.x_nm, p.y_nm)).or_default().push(i);
        }
    }
    if by_end.values().any(|ids| ids.len() > 2) {
        return Err(CommandError::InvalidParams("whole_track requires unbranched selected runs".into()));
    }
    let mut remaining: BTreeSet<_> = (0..rows.len()).collect();
    let mut result = Vec::new();
    while let Some(i) = remaining.pop_first() {
        let mut group = Vec::new();
        let mut todo = vec![i];
        while let Some(j) = todo.pop() {
            group.push(j);
            let track = &rows[j].track;
            if track.locked {
                continue;
            }
            for p in [track.start, track.end] {
                for &k in &by_end[&(track.layer, p.x_nm, p.y_nm)] {
                    if !rows[k].track.locked && remaining.remove(&k) {
                        todo.push(k);
                    }
                }
            }
        }
        group.sort_unstable();
        result.push(group);
    }
    Ok(result)
}

/// The first pad-limit or clearance stop for widening every member of `group` to `width`
/// against the current overlay, or `None` when the whole group fits.
fn group_stop(overlay: &Overlay<'_>, outline: &Outline, rows: &[Row], group: &[usize], width: i64) -> Result<Option<Stop>, CommandError> {
    for &i in group {
        let row = &rows[i];
        if let Some((cap, land)) = &row.contacts.land_cap
            && width > *cap
        {
            return Ok(Some(Stop::new("pad_limit", Some(land))));
        }
        if let Some(stop) = row.probe(overlay, outline).clearance(width, &row.contacts)? {
            return Ok(Some(stop));
        }
    }
    Ok(None)
}

/// Widen all eligible groups one width round at a time. Every group in a round is tried
/// against the same round-start widths, so the result does not depend on UUID order. Groups
/// that fit are installed together; any group that then clashes with another group grown in
/// the same round is rolled back to its round-start width and stopped. A whole run is
/// therefore kept or rolled back as one unit. A run already stopped by a member (for
/// example a narrowing) reports that member's stop on every member.
async fn widen(overlay: &mut Overlay<'_>, outline: &Outline, rows: &mut [Row], spec: &Widen, whole: bool) -> Result<(), CommandError> {
    let groups = groups(rows, whole)?;
    for group in &groups {
        if let Some(stop) = group.iter().find_map(|&i| rows[i].stop.clone()) {
            for &i in group {
                if rows[i].stop.is_none() {
                    rows[i].stop = Some(stop.clone());
                }
            }
        }
    }
    let rounds: BTreeSet<_> = spec.steps_nm.values().flatten().copied().collect();
    for width in rounds {
        let start: Vec<i64> = rows.iter().map(|row| row.width_nm).collect();
        let mut grown = Vec::new();
        for (group_index, group) in groups.iter().enumerate() {
            yield_unit().await;
            let layer = rows[group[0]].track.layer;
            if !spec.steps_nm.get(&layer).is_some_and(|steps| steps.contains(&width))
                || group.iter().any(|&i| rows[i].stop.is_some() || width <= rows[i].preferred)
            {
                continue;
            }
            match group_stop(overlay, outline, rows, group, width)? {
                Some(stop) => group.iter().for_each(|&i| rows[i].stop = Some(stop.clone())),
                None => grown.push(group_index),
            }
        }
        for &group_index in &grown {
            for &i in &groups[group_index] {
                rows[i].install(overlay, width)?;
            }
        }
        let mut clashed = vec![false; grown.len()];
        let mut clashes = Vec::new();
        for (pos, &group_index) in grown.iter().enumerate() {
            yield_unit().await;
            if let Some(stop) = group_stop(overlay, outline, rows, &groups[group_index], width)? {
                clashed[pos] = true;
                clashes.push((group_index, stop));
            }
        }
        for (group_index, stop) in &clashes {
            for &i in &groups[*group_index] {
                rows[i].install(overlay, start[i])?;
                rows[i].stop = Some(stop.clone());
            }
        }
        for (pos, group_index) in grown.into_iter().enumerate() {
            if !clashed[pos] {
                groups[group_index].iter().for_each(|&i| rows[i].steps_taken_nm.push(width));
            }
        }
    }
    Ok(())
}

/// Rule targets for one unlocked selected segment.
struct Target {
    minimum: i64,
    capped: i64,
    pad_stop: Option<Stop>,
}

/// Plain retrace of every unlocked row to its target, independent of UUID order:
/// 1. every row that must shrink is installed at its target first (shrinking at a fixed
///    centerline cannot create a violation);
/// 2. every row is planned against that same shared state, with no installs in between;
/// 3. all plans are installed, and any row that grew is re-checked against the settled
///    selection; rows whose growth clashes with another selected row's growth keep their
///    shrink-only width (at least the minimum) and report the clash;
/// 4. contacts are verified against the settled selection, and each narrowing is recorded
///    as both the narrowing and the row's stop, so widening never contradicts it.
async fn retrace(overlay: &mut Overlay<'_>, outline: &Outline, rows: &mut [Row], targets: &[Option<Target>]) -> Result<(), CommandError> {
    for (row, target) in rows.iter_mut().zip(targets) {
        if let Some(target) = target {
            row.install(overlay, row.track.width_nm.min(target.capped))?;
        }
    }
    let floor: Vec<i64> = rows.iter().map(|row| row.width_nm).collect();
    let mut plans = Vec::with_capacity(rows.len());
    for (row, target) in rows.iter().zip(targets) {
        yield_unit().await;
        plans.push(match target {
            Some(target) => Some(row.probe(overlay, outline).largest_clear(target.minimum, target.capped, &row.contacts)?),
            None => None,
        });
    }
    for (row, plan) in rows.iter_mut().zip(&plans) {
        if let Some((width, _)) = plan {
            row.install(overlay, *width)?;
        }
    }
    let mut clashes = Vec::new();
    for (i, (row, plan)) in rows.iter().zip(&plans).enumerate() {
        yield_unit().await;
        if let Some((width, _)) = plan
            && *width > floor[i]
            && let Some(stop) = row.probe(overlay, outline).clearance(*width, &row.contacts)?
        {
            clashes.push((i, stop));
        }
    }
    for (i, stop) in &clashes {
        let minimum = targets[*i].as_ref().map_or(floor[*i], |target| target.minimum);
        let width = floor[*i].max(minimum);
        rows[*i].install(overlay, width)?;
        plans[*i] = Some((width, Some(stop.clone())));
    }
    for (i, _) in &clashes {
        yield_unit().await;
        let row = &rows[*i];
        if row.probe(overlay, outline).clearance(row.width_nm, &row.contacts)?.is_some() {
            return Err(CommandError::InvalidParams(format!("Track {} cannot meet its minimum width without a violation.", row.track.id)));
        }
    }
    for ((row, target), plan) in rows.iter_mut().zip(targets).zip(plans) {
        yield_unit().await;
        let (Some(target), Some((width, stop))) = (target, plan) else { continue };
        if let Some(stop) = row.probe(overlay, outline).retain_contacts(width, &row.contacts) {
            return Err(CommandError::InvalidParams(format!("Retracing {} would disconnect {}.", row.track.id, stop.blocker.unwrap_or_default())));
        }
        if let Some(reason) = stop.or_else(|| target.pad_stop.clone()) {
            row.narrowed = Some((width, reason.clone()));
            row.stop = Some(reason);
        }
    }
    Ok(())
}

/// Result of a completed retrace preparation, ready for shared validation and atomic commit.
pub(super) struct PreparedRetrace {
    pub(super) candidate: Option<Project>,
    pub(super) report: Value,
}

/// Resumable planner for `pcb.retrace_tracks`. Dropping the planner cancels remaining work
/// cleanly without changing the board, revision or undo history.
pub(super) struct Planner {
    work: Pin<Box<dyn Future<Output = Result<PreparedRetrace, CommandError>> + Send>>,
    completed: usize,
}

impl Planner {
    /// Capture immutable inputs and a prepared clearance query; planning advances per `step`.
    pub(super) fn new(
        snapshot: Arc<Project>,
        target: BoardTarget,
        revision: u64,
        query: Arc<ClearanceQuery>,
        params: Arc<Value>,
        report_budget: usize,
    ) -> Self {
        Self { work: Box::pin(async move { prepare(&snapshot, target, revision, &query, &params, report_budget).await }), completed: 0 }
    }

    /// Consume at most `budget` logical units, keeping overlay and round state between polls.
    pub(super) fn step(&mut self, budget: usize) -> Option<Result<PreparedRetrace, CommandError>> {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..budget {
            match self.work.as_mut().poll(&mut context) {
                Poll::Ready(result) => return Some(result),
                Poll::Pending => self.completed = self.completed.saturating_add(1),
            }
        }
        None
    }

    /// Completed planning units for progress reporting.
    pub(super) fn completed(&self) -> usize {
        self.completed
    }
}

/// Plan fixed-centerline rule retracing and optional widening against one immutable snapshot
/// and prepared clearance query, yielding regularly for responsive cancellation.
async fn prepare(
    snapshot: &Arc<Project>,
    target: BoardTarget,
    revision: u64,
    query: &ClearanceQuery,
    params: &Value,
    report_budget: usize,
) -> Result<PreparedRetrace, CommandError> {
    let view = snapshot.board_view(target).ok_or_else(|| CommandError::NotFound("Unknown board".into()))?;
    let selected = super::ids(params, "tracks", |id| view.tracks().binary_search_by_key(id, |track| track.id).is_ok())?;
    if selected.is_empty() || selected.len() > MAX_SELECTION {
        return Err(CommandError::InvalidParams(format!("Select 1 to {MAX_SELECTION} straight track segments.")));
    }
    let mut spec: Option<Widen> = params.get("widen").map(parse_widen).transpose().map_err(CommandError::InvalidParams)?;
    let mut sorted = false;
    if let Some(spec) = &mut spec {
        for (layer, steps) in &mut spec.steps_nm {
            if !view.layers().iter().any(|item| item.id == *layer && item.purpose == crate::board::setup::LayerPurpose::Copper) {
                return Err(CommandError::InvalidParams(format!("{layer} is not a copper layer on this board.")));
            }
            sorted |= !steps.is_sorted();
            steps.sort_unstable();
        }
    }

    let rules = query.authority().rules().values;
    let policies = query.authority().class_rules();
    let mut sources = BTreeMap::new();
    for (index, item) in query.objects().iter().enumerate() {
        if index & 63 == 0 {
            yield_unit().await;
        }
        if item.kind == ObjectKind::Track
            && let Ok(id) = Uuid::parse_str(&item.name)
            && selected.contains(&id)
        {
            sources.insert(id, index);
        }
    }
    let mut overlay = query.overlay();
    let outline = view.outline_edges();
    let mut rows = Vec::with_capacity(selected.len());
    let mut targets = Vec::with_capacity(selected.len());
    for id in &selected {
        yield_unit().await;
        let Ok(pos) = view.tracks().binary_search_by_key(id, |track| track.id) else {
            return Err(CommandError::InvalidParams("tracks must be unique IDs of existing board items".into()));
        };
        let track = &view.tracks()[pos];
        let Some(&source) = sources.get(&track.id) else { return Err(CommandError::Unavailable("Track contour unavailable.".into())) };
        let policy = policies.and_then(|p| p.rules_for(&query.objects()[source].name));
        let hard = policy.map_or(rules, |p| p.hard_values(rules));
        let minimum = hard.min_track_width_nm.max(MIN_WIDTH_NM);
        let preferred = if track.locked { track.width_nm } else { policy.map_or(Ok(rules.preferred_track_width_nm), |p| p.track_width(None))? };
        let contacts = Contacts::capture(query, source, track)?;
        let row = Row {
            track: track.clone(),
            source,
            width_nm: track.width_nm,
            preferred,
            edge_nm: hard.edge_clearance_nm,
            contacts,
            narrowed: None,
            steps_taken_nm: Vec::new(),
            stop: track.locked.then(|| Stop::new("locked", None)),
        };
        let target_rule = if track.locked {
            None
        } else {
            let (capped, pad_stop) = match &row.contacts.land_cap {
                Some((cap, land)) if *cap < preferred => (*cap, Some(Stop::new("pad_limit", Some(land)))),
                _ => (preferred, None),
            };
            if capped < minimum {
                return Err(CommandError::InvalidParams(format!("Track {} has no width satisfying the minimum and joined pad limit.", track.id)));
            }
            Some(Target { minimum, capped, pad_stop })
        };
        rows.push(row);
        targets.push(target_rule);
    }
    retrace(&mut overlay, &outline, &mut rows, &targets).await?;
    if let Some(spec) = &spec {
        widen(&mut overlay, &outline, &mut rows, spec, params["widen_scope"] == "whole_track").await?;
    }
    let changed: BTreeMap<_, _> = rows.iter().filter(|r| r.width_nm != r.track.width_nm).map(|r| (r.track.id, r.width_nm)).collect();
    let narrowings: Vec<_> = rows
        .iter()
        .filter_map(|r| {
            r.narrowed.as_ref().map(|(width, stop)| json!({"track":r.track.id,"preferred_nm":r.preferred,"retrace_width_nm":width,"stop":stop}))
        })
        .collect();
    let segments: Vec<_> = rows
        .iter()
        .map(|r| {
            json!({"track":r.track.id,"old_width_nm":r.track.width_nm,"new_width_nm":r.width_nm,
        "steps_taken_nm":r.steps_taken_nm,"stop":r.stop.clone().unwrap_or_else(|| Stop::new("last_step", None))})
        })
        .collect();
    let locked: Vec<_> = rows.iter().filter(|r| r.track.locked).map(|r| r.track.id).collect();
    let report = json!({"board":target.board,"changed":!changed.is_empty(),"locked_count":locked.len(),"locked":locked,
        "steps_sorted":sorted,"narrowed":narrowings,"segments":segments});
    yield_unit().await;
    if !report_fits(&report, report_budget) {
        return Err(CommandError::CapExceeded("Retrace report exceeds 1 MiB; select fewer tracks.".into()));
    }
    // Build the candidate for both preview and apply so shared size and net validation run identically.
    let candidate = if changed.is_empty() {
        None
    } else {
        let mut next = (**snapshot).clone();
        let board = Arc::make_mut(&mut next.board);
        for (&id, &width) in &changed {
            if let Ok(pos) = board.tracks.binary_search_by_key(&id, |track| track.id) {
                board.tracks[pos].width_nm = width;
                board.tracks[pos].validate().map_err(CommandError::InvalidParams)?;
            }
        }
        protect_locked(snapshot, &next)?;
        Some(next)
    };
    let envelope = json!({"revision": revision, "retrace_tracks": report});
    Ok(PreparedRetrace { candidate, report: envelope })
}

impl Session {
    /// `pcb.retrace_tracks`: retrace the selected straight segments to their effective
    /// preferred width at fixed centerlines, optionally widen them in steps, and publish the
    /// result as one undo step through the shared copper preparation job (or only report it on
    /// `dry_run`).
    pub(crate) fn retrace_tracks(&mut self, params: &Value) -> Result<Value, CommandError> {
        self.retrace_tracks_within(params, RETRACE_REPORT_MAX_BYTES)
    }

    /// [`Self::retrace_tracks`] with an explicit report byte budget.
    pub(crate) fn retrace_tracks_within(&mut self, params: &Value, report_budget: usize) -> Result<Value, CommandError> {
        let mut job = self.prepare_retrace_tracks_within(params, report_budget)?;
        while !job.step(1024) {}
        let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("Retrace preparation returned no result.".into()))?;
        self.commit_copper_edit_with_report(prepared)?.1.ok_or_else(|| CommandError::Unavailable("Retrace preparation returned no report.".into()))
    }
}
