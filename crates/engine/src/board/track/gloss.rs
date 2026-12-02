//! Pull-tight gloss of existing copper track chains in the same homotopy class.
//!
//! Only the addressed, unlocked segments take part (`scope: "selected"`). Locked segments,
//! junctions (degree != 2), and track ends touching a via or pad stay pinned so deliberate
//! geometry and connectivity are preserved. Within each unlocked chain of equal layer and
//! width, iterative corner cutting tries shorter 45° posture shortcuts (direct or two-leg
//! 45° elbows) and accepts a replacement only when it strictly reduces length (or preserves
//! length with fewer corners), stays in the same homotopy class (encloses no other copper or
//! mechanical obstacle), avoids self-intersection, and passes the shared overlay clearance
//! probe and board-outline edge clearance checks (for example IPC-2221A §6.3 Table 6-1
//! conductor spacing when configured on the board).
//!
//! Three strength levels are supported: `off` performs collinear and stacked-duplicate
//! cleanup only, `weak` limits pull-tight to local two-segment corners, and `strong`
//! (default) revisits selected chains until a sweep makes no changes. Repeating strong
//! gloss on the surviving selection is a no-op. If its work bounds are exhausted before
//! convergence, the command refuses the edit rather than publishing a partial result. Applying
//! deletes and reshapes through the shared track commands in one private transaction and
//! publishes one undo step; `dry_run` returns the same diff without changing revision or
//! history.
use super::{
    merge::{Obstacles, report_fits, selected_ids},
    *,
};
use crate::board::{
    clearance::{ClearanceQuery, ObstacleId, Overlay},
    drc,
    geometry::{Contour, continues_straight},
    route::{Posture, elbow},
    view::BoardTarget,
    work::yield_unit,
};
use std::{
    future::Future,
    ops::Bound,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

/// Accepted `scope` spellings for `pcb.gloss_tracks`.
pub(crate) const SCOPE_NAMES: [&str; 1] = ["selected"];

/// Maximum accepted pull-tight moves per chain in one sweep. Each move improves
/// `(length, corners)`; strong gloss probes once more at the limit to prove stability.
const MAX_CHAIN_MOVES: usize = 64;

/// Maximum sweeps of the surviving selection, including the confirming no-change sweep.
pub(super) const MAX_STRONG_SWEEPS: usize = 64;

// Counts obstacle points inspected inside homotopy bounding boxes so scale regressions can
// prove distant board objects are skipped by the spatial index. Calling test thread only.
#[cfg(test)]
std::thread_local! {
    static HOMOTOPY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reset and read the per-thread homotopy obstacle-point visit counter for scale tests.
#[cfg(test)]
pub(super) fn take_homotopy_visits() -> usize {
    HOMOTOPY_VISITS.with(|visits| visits.replace(0))
}

/// Result of a completed gloss preparation, ready for atomic publication or dry-run reporting.
pub(super) struct PreparedGloss {
    pub(super) candidate: Option<Project>,
    pub(super) report: Value,
    pub(super) dry_run: bool,
}

/// Own the immutable inputs while any native or browser work queue advances track glossing.
/// Dropping the continuation cancels all remaining work without publishing any edit.
pub(super) struct Planner {
    work: Pin<Box<dyn Future<Output = Result<PreparedGloss, CommandError>> + Send>>,
    completed: usize,
}

impl Planner {
    /// Capture only owned inputs; the first planning unit runs when polled.
    pub(super) fn new(
        snapshot: Arc<Project>,
        target: BoardTarget,
        revision: u64,
        history_root_revision: u64,
        params: Arc<Value>,
        report_budget: usize,
        sweep_limit: usize,
    ) -> Self {
        Self {
            work: Box::pin(async move { prepare(&snapshot, target, revision, history_root_revision, &params, report_budget, sweep_limit).await }),
            completed: 0,
        }
    }

    /// Consume at most `budget` units, retaining sweep and chain state between polls.
    pub(super) fn step(&mut self, budget: usize) -> Option<Result<PreparedGloss, CommandError>> {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..budget {
            match self.work.as_mut().poll(&mut context) {
                Poll::Ready(result) => return Some(result),
                Poll::Pending => self.completed = self.completed.saturating_add(1),
            }
        }
        None
    }

    /// Logical progress, not an estimate of total work on a dense board.
    pub(super) fn completed(&self) -> usize {
        self.completed
    }
}

/// Floating-point tolerance in nanometres for comparing segment path lengths.
const LENGTH_EPS_NM: f64 = 1e-6;

/// Deterministic UUID prefix for temporary overlay anchors and glossed chain segments.
/// Never persisted to the project; used only inside a disposable `Overlay`.
const OVERLAY_ANCHOR_ID: Uuid = Uuid::from_u128(0x676c_6f73_735f_616e_6368_6f72_0000_0001);
const OVERLAY_SEGMENT_BASE: u128 = 0x676c_6f73_735f_7365_6700_0000_0000;

/// Gloss strength level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Strength {
    /// Cleanup only: merge collinear and stacked duplicate segments without moving vertices.
    Off,
    /// Local pull-tight across adjacent two-segment corners.
    Weak,
    /// Full pull-tight across multi-corner detours in the same homotopy class.
    #[default]
    Strong,
}

impl Strength {
    /// Stable spellings accepted by command clients.
    pub(crate) const NAMES: [&'static str; 3] = ["off", "weak", "strong"];

    /// Parse the optional `strength` parameter, defaulting to `strong` and rejecting any
    /// spelling outside [`Self::NAMES`] as invalid params.
    fn parse(value: Option<&str>) -> Result<Self, CommandError> {
        match value.unwrap_or("strong") {
            "off" => Ok(Self::Off),
            "weak" => Ok(Self::Weak),
            "strong" => Ok(Self::Strong),
            _ => Err(CommandError::InvalidParams("strength must be off, weak, or strong".into())),
        }
    }

    /// Stable report spelling of this strength (one of [`Self::NAMES`]).
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Weak => "weak",
            Self::Strong => "strong",
        }
    }
}

/// A maximal simple chain of unlocked selected tracks sharing one layer and width, bounded by
/// pinned endpoints (free ends, junctions, pads, vias, or width/selection boundaries).
#[derive(Clone, Debug)]
struct Chain {
    layer: Uuid,
    width_nm: i64,
    track_ids: Vec<Uuid>,
    vertices: Vec<Point>,
}

/// Shared board clearance state while glossing chains sequentially so later chains respect
/// earlier chains' updated positions. Source and replacement obstacle points are indexed by
/// X coordinate per layer so homotopy checks query only points inside each shortcut's box.
struct GlossContext<'a> {
    query: &'a ClearanceQuery,
    overlay: Overlay<'a>,
    outline: drc::Outline,
    track_to_src: BTreeMap<Uuid, usize>,
    added_islands: BTreeMap<Uuid, usize>,
    source_points: BTreeMap<Uuid, Vec<(i64, Point, usize, bool)>>,
    glossed_points: BTreeMap<Uuid, BTreeSet<(i64, i64)>>,
    next_added_seq: u128,
}

/// Euclidean length of one segment in nanometres.
fn seg_len(a: Point, b: Point) -> f64 {
    ((b.x_nm - a.x_nm) as f64).hypot((b.y_nm - a.y_nm) as f64)
}

/// Total Euclidean length of a polyline in nanometres.
fn path_len(points: &[Point]) -> f64 {
    points.windows(2).map(|leg| seg_len(leg[0], leg[1])).sum()
}

/// Exact 2D cross product `(a - o) x (b - o)` in `i128`.
fn cross_i128(o: Point, a: Point, b: Point) -> i128 {
    (i128::from(a.x_nm) - i128::from(o.x_nm)) * (i128::from(b.y_nm) - i128::from(o.y_nm))
        - (i128::from(a.y_nm) - i128::from(o.y_nm)) * (i128::from(b.x_nm) - i128::from(o.x_nm))
}

/// Exact 2D dot product `(a - o) . (b - o)` in `i128`.
fn dot_i128(o: Point, a: Point, b: Point) -> i128 {
    (i128::from(a.x_nm) - i128::from(o.x_nm)) * (i128::from(b.x_nm) - i128::from(o.x_nm))
        + (i128::from(a.y_nm) - i128::from(o.y_nm)) * (i128::from(b.y_nm) - i128::from(o.y_nm))
}

/// Whether `p` lies on the closed segment `a`–`b`.
fn point_on_segment(p: Point, a: Point, b: Point) -> bool {
    cross_i128(a, b, p) == 0
        && p.x_nm >= a.x_nm.min(b.x_nm)
        && p.x_nm <= a.x_nm.max(b.x_nm)
        && p.y_nm >= a.y_nm.min(b.y_nm)
        && p.y_nm <= a.y_nm.max(b.y_nm)
}

/// Whether closed segments `a`–`b` and `c`–`d` intersect or touch anywhere.
fn segments_intersect_or_touch(a: Point, b: Point, c: Point, d: Point) -> bool {
    let o1 = cross_i128(a, b, c).signum();
    let o2 = cross_i128(a, b, d).signum();
    let o3 = cross_i128(c, d, a).signum();
    let o4 = cross_i128(c, d, b).signum();
    if o1 != 0 && o2 != 0 && o3 != 0 && o4 != 0 {
        return o1 != o2 && o3 != o4;
    }
    point_on_segment(c, a, b) || point_on_segment(d, a, b) || point_on_segment(a, c, d) || point_on_segment(b, c, d)
}

/// Whether `p` lies strictly inside the closed polygon `loop_pts` (non-zero winding number,
/// boundary excluded), using exact integer arithmetic.
fn strictly_inside_loop(p: Point, loop_pts: &[Point]) -> bool {
    let n = loop_pts.len();
    if n < 3 {
        return false;
    }
    let mut winding: i32 = 0;
    for i in 0..n {
        let a = loop_pts[i];
        let b = loop_pts[(i + 1) % n];
        if point_on_segment(p, a, b) {
            return false;
        }
        if a.y_nm <= p.y_nm {
            if b.y_nm > p.y_nm && cross_i128(a, b, p) > 0 {
                winding += 1;
            }
        } else if b.y_nm <= p.y_nm && cross_i128(a, b, p) < 0 {
            winding -= 1;
        }
    }
    winding != 0
}

/// Whether `cand` (replacing `verts[i..=j]`) intersects or folds back onto the rest of the
/// same chain (`verts[0..=i]` or `verts[j..]`).
fn candidate_self_intersects(verts: &[Point], i: usize, j: usize, cand: &[Point]) -> bool {
    let cand_legs = cand.len().saturating_sub(1);
    for c_idx in 0..cand_legs {
        let (u, v) = (cand[c_idx], cand[c_idx + 1]);
        // Check against legs before `i`.
        for k in 0..i {
            let (p, q) = (verts[k], verts[k + 1]);
            if c_idx == 0 && k + 1 == i {
                // Shared endpoint `q == u == verts[i]`: reject 180° foldback onto `p`–`q`.
                if cross_i128(u, p, v) == 0 && dot_i128(u, p, v) > 0 {
                    return true;
                }
            } else if segments_intersect_or_touch(u, v, p, q) {
                return true;
            }
        }
        // Check against legs after `j`.
        for k in j..verts.len().saturating_sub(1) {
            let (p, q) = (verts[k], verts[k + 1]);
            if c_idx + 1 == cand_legs && k == j {
                // Shared endpoint `v == p == verts[j]`: reject 180° foldback onto `p`–`q`.
                if cross_i128(v, u, q) == 0 && dot_i128(v, u, q) > 0 {
                    return true;
                }
            } else if segments_intersect_or_touch(u, v, p, q) {
                return true;
            }
        }
    }
    false
}

/// Remove any interior vertex where consecutive legs continue straight in the same direction.
fn collapse_collinear(verts: &mut Vec<Point>) {
    let mut idx = 1;
    while idx + 1 < verts.len() {
        if continues_straight(verts[idx - 1], verts[idx], verts[idx + 1]) {
            verts.remove(idx);
        } else {
            idx += 1;
        }
    }
}

/// Total Euclidean length (rounded to whole nanometres) of the tracks in `active`.
fn total_length_nm(view: BoardView<'_>, active: &BTreeSet<Uuid>) -> u64 {
    let sum: f64 = view.tracks().iter().filter(|t| active.contains(&t.id)).map(|t| seg_len(t.start, t.end)).sum();
    sum.round().max(0.) as u64
}

/// Decompose `active` unlocked tracks into maximal simple chains sharing `(layer, width_nm)`.
async fn decompose_chains(view: BoardView<'_>, active: &BTreeSet<Uuid>) -> Vec<Chain> {
    let tracks = view.tracks();
    let mut board_ends: BTreeMap<(Uuid, i64, i64), usize> = BTreeMap::new();
    let mut active_by_id: BTreeMap<Uuid, &Track> = BTreeMap::new();
    let mut adj: BTreeMap<(Uuid, i64, i64), Vec<Uuid>> = BTreeMap::new();
    for (index, track) in tracks.iter().enumerate() {
        if index & 63 == 0 {
            yield_unit().await;
        }
        for end in [track.start, track.end] {
            *board_ends.entry((track.layer, end.x_nm, end.y_nm)).or_default() += 1;
        }
        if active.contains(&track.id) && !track.locked {
            active_by_id.insert(track.id, track);
            adj.entry((track.layer, track.start.x_nm, track.start.y_nm)).or_default().push(track.id);
            adj.entry((track.layer, track.end.x_nm, track.end.y_nm)).or_default().push(track.id);
        }
    }
    for ids in adj.values_mut() {
        ids.sort();
    }
    let obstacles = Obstacles::new_async(view.project(), view).await;
    let is_free_interior = |layer: Uuid, width_nm: i64, at: Point| -> bool {
        let key = (layer, at.x_nm, at.y_nm);
        if board_ends.get(&key) != Some(&2) {
            return false;
        }
        let Some(incident) = adj.get(&key) else { return false };
        if incident.len() != 2 {
            return false;
        }
        let same_width = incident.iter().all(|id| active_by_id.get(id).is_some_and(|t| t.width_nm == width_nm));
        same_width && !obstacles.touch(at, layer, width_nm)
    };

    let mut visited: BTreeSet<Uuid> = BTreeSet::new();
    let mut chains = Vec::new();
    let walk_from = |start_id: Uuid, start_pt: Point, visited: &mut BTreeSet<Uuid>| -> Chain {
        let first = active_by_id[&start_id];
        let layer = first.layer;
        let width_nm = first.width_nm;
        let mut track_ids = vec![start_id];
        visited.insert(start_id);
        let mut cur = if first.start == start_pt { first.end } else { first.start };
        let mut vertices = vec![start_pt, cur];
        while cur != start_pt && is_free_interior(layer, width_nm, cur) {
            let key = (layer, cur.x_nm, cur.y_nm);
            let next_id = adj.get(&key).and_then(|ids| ids.iter().copied().find(|id| !visited.contains(id)));
            let Some(next_id) = next_id else { break };
            let next_track = active_by_id[&next_id];
            visited.insert(next_id);
            track_ids.push(next_id);
            cur = if next_track.start == cur { next_track.end } else { next_track.start };
            vertices.push(cur);
        }
        Chain { layer, width_nm, track_ids, vertices }
    };

    // Pass 1: open chains anchored at a pinned endpoint.
    for (index, (&id, &track)) in active_by_id.iter().enumerate() {
        if index & 63 == 0 {
            yield_unit().await;
        }
        if visited.contains(&id) {
            continue;
        }
        let start_pinned = !is_free_interior(track.layer, track.width_nm, track.start);
        let end_pinned = !is_free_interior(track.layer, track.width_nm, track.end);
        if start_pinned {
            chains.push(walk_from(id, track.start, &mut visited));
        } else if end_pinned {
            chains.push(walk_from(id, track.end, &mut visited));
        }
    }
    // Pass 2: pure closed cycles (no pinned vertex) break deterministically at lowest-UUID start.
    for (index, (&id, &track)) in active_by_id.iter().enumerate() {
        if index & 63 == 0 {
            yield_unit().await;
        }
        if !visited.contains(&id) {
            chains.push(walk_from(id, track.start, &mut visited));
        }
    }
    chains
}

impl<'a> GlossContext<'a> {
    /// Build a gloss context over `query`'s pre-gloss obstacles, mapping each view track to
    /// its source object index, indexing obstacle reference points per layer by X coordinate,
    /// and starting from an empty working overlay.
    async fn new(query: &'a ClearanceQuery, view: BoardView<'_>) -> Self {
        let mut track_to_src = BTreeMap::new();
        let mut source_points: BTreeMap<Uuid, Vec<(i64, Point, usize, bool)>> = BTreeMap::new();
        let tracks = view.tracks();
        // `query.objects()` holds pads first, then `view.tracks()` in exact slice order.
        let objects = query.objects();
        for (src_idx, object) in objects.iter().enumerate() {
            if src_idx & 63 == 0 {
                yield_unit().await;
            }
            if let Ok(id) = Uuid::parse_str(&object.name)
                && tracks.binary_search_by_key(&id, |t| t.id).is_ok()
            {
                track_to_src.insert(id, src_idx);
            }
            let has_core_ends = !object.mechanical && object.contour.core[0] != object.contour.core[1];
            for &layer in &object.layers {
                let list = source_points.entry(layer).or_default();
                list.push((object.at.x_nm, object.at, src_idx, false));
                if has_core_ends {
                    list.push((object.contour.core[0].x_nm, object.contour.core[0], src_idx, true));
                    list.push((object.contour.core[1].x_nm, object.contour.core[1], src_idx, true));
                }
            }
        }
        for list in source_points.values_mut() {
            yield_unit().await;
            list.sort_unstable_by_key(|&(x, ..)| x);
        }
        Self {
            query,
            overlay: query.overlay(),
            outline: view.outline_edges(),
            track_to_src,
            added_islands: BTreeMap::new(),
            source_points,
            glossed_points: BTreeMap::new(),
            next_added_seq: 1,
        }
    }

    /// Whether replacing `old_slice` with `cand` (sharing endpoints) sweeps over no obstacle
    /// point on `chain.layer`, keeping the route in the same homotopy class. Source copper
    /// already removed from the working overlay by an earlier glossed chain is skipped; that
    /// chain's replacement vertices come from `glossed_points` instead. Queries only obstacle
    /// points inside the swept loop's X range so large boards avoid per-chain full scans.
    fn homotopy_clear(&self, chain: &Chain, chain_src: &BTreeSet<usize>, old_slice: &[Point], cand: &[Point]) -> bool {
        if old_slice.len() < 2 || cand.len() < 2 {
            return true;
        }
        let mut loop_pts = Vec::with_capacity(old_slice.len() + cand.len().saturating_sub(2));
        loop_pts.extend_from_slice(old_slice);
        if cand.len() > 2 {
            for &point in cand[1..cand.len() - 1].iter().rev() {
                loop_pts.push(point);
            }
        }
        if loop_pts.len() < 3 {
            return true;
        }
        let (mut min_x, mut max_x) = (i64::MAX, i64::MIN);
        let (mut min_y, mut max_y) = (i64::MAX, i64::MIN);
        for &pt in &loop_pts {
            min_x = min_x.min(pt.x_nm);
            max_x = max_x.max(pt.x_nm);
            min_y = min_y.min(pt.y_nm);
            max_y = max_y.max(pt.y_nm);
        }
        if min_x.saturating_add(1) >= max_x || min_y.saturating_add(1) >= max_y {
            return true;
        }
        let start = chain.vertices[0];
        let end = chain.vertices[chain.vertices.len() - 1];
        let half = chain.width_nm as f64 / 2.;
        if let Some(points) = self.source_points.get(&chain.layer) {
            let first = points.partition_point(|&(x, ..)| x <= min_x);
            for &(x, pt, idx, is_core) in &points[first..] {
                if x >= max_x {
                    break;
                }
                #[cfg(test)]
                HOMOTOPY_VISITS.with(|visits| visits.set(visits.get() + 1));
                if pt.y_nm <= min_y || pt.y_nm >= max_y || (is_core && (pt == start || pt == end)) {
                    continue;
                }
                if chain_src.contains(&idx) || self.overlay.object(ObstacleId::Source(idx)).is_none() {
                    continue;
                }
                let object = &self.query.objects()[idx];
                if object.contour.overlaps_segment(start, start, half) || object.contour.overlaps_segment(end, end, half) {
                    continue;
                }
                if strictly_inside_loop(pt, &loop_pts) {
                    return false;
                }
            }
        }
        if let Some(extra) = self.glossed_points.get(&chain.layer) {
            for &(x, y) in extra.range((Bound::Excluded((min_x, i64::MAX)), Bound::Excluded((max_x, i64::MIN)))) {
                #[cfg(test)]
                HOMOTOPY_VISITS.with(|visits| visits.set(visits.get() + 1));
                if y <= min_y || y >= max_y {
                    continue;
                }
                let pt = Point { x_nm: x, y_nm: y };
                if pt == start || pt == end {
                    continue;
                }
                if strictly_inside_loop(pt, &loop_pts) {
                    return false;
                }
            }
        }
        true
    }

    /// Whether a single posture leg `a`–`b` satisfies clearance, net isolation, and board
    /// outline edge clearance against the current overlay.
    fn leg_clear(&self, layer: Uuid, width_nm: i64, first_src: usize, chain_island: usize, a: Point, b: Point) -> Result<bool, CommandError> {
        if !Posture::Diagonal.allows(a, b) {
            return Ok(false);
        }
        let contour = Contour::capsule(a, b, width_nm as f64 / 2.);
        let results = self.overlay.probe(&contour, &[layer], Some(ObstacleId::Added(OVERLAY_ANCHOR_ID)))?;
        let anchor_nets = self.query.objects().get(first_src).map_or(&[][..], |obj| obj.intended_nets.as_slice());
        for decision in &results.decisions {
            let Some(object) = self.overlay.object(decision.obstacle) else { continue };
            let object_island = match decision.obstacle {
                ObstacleId::Source(_) => object.island,
                ObstacleId::Added(id) => self.added_islands.get(&id).copied().unwrap_or(object.island),
            };
            if !object.mechanical && !decision.conflicting_nets && object_island == chain_island {
                continue;
            }
            let same_net = anchor_nets.len() == 1 && anchor_nets == object.intended_nets.as_slice();
            if decision.conflicting_nets || decision.clearance_violation || (decision.touches && !same_net) {
                return Ok(false);
            }
        }
        let baseline = self.query.authority().rules().values;
        let rules = results.probe_rules.as_ref().map_or(baseline, |applied| applied.hard_values(baseline));
        Ok(self.outline.allows_copper(&contour, rules.edge_clearance_nm))
    }

    /// Whether any external copper in the current overlay touches `chain` away from both of
    /// its endpoints (read-only). A contact through an unchanged endpoint remains connected.
    /// Any external copper that touches only elsewhere pins the chain; a shorter clear route
    /// alone cannot prove topology.
    fn has_unpinned_attachment(&self, chain: &Chain, src: &BTreeSet<usize>) -> Result<bool, CommandError> {
        let half = chain.width_nm as f64 / 2.;
        let layer = [chain.layer];
        let anchors = [chain.vertices[0], chain.vertices[chain.vertices.len() - 1]].map(|p| Contour::capsule(p, p, half));
        for pair in chain.vertices.windows(2) {
            let leg = Contour::capsule(pair[0], pair[1], half);
            for id in self.overlay.candidates(&leg, &layer)? {
                if matches!(id, ObstacleId::Source(index) if src.contains(&index)) {
                    continue;
                }
                if self
                    .overlay
                    .object(id)
                    .is_some_and(|obj| !obj.mechanical && obj.contour.gap(&leg) <= 0. && anchors.iter().all(|end| obj.contour.gap(end) > 0.))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Pull-tight gloss one chain in place, updating the shared overlay with its final legs.
    /// The chain's sources are hidden behind a zero-radius net anchor while shortcuts are
    /// searched. An unchanged chain restores its source slots; a changed chain publishes its
    /// final legs and vertices for later chains. A clearance-probe error during the search is
    /// returned after the anchor is released and before any leg is published; overlay errors
    /// (for example `CapExceeded`) propagate and abort the whole private transaction.
    async fn gloss_chain(&mut self, chain: &Chain, strength: Strength) -> Result<Vec<Point>, CommandError> {
        let mut verts = chain.vertices.clone();
        if strength == Strength::Off || verts.len() < 3 {
            return Ok(verts);
        }
        let src_indices: Vec<usize> = chain.track_ids.iter().filter_map(|id| self.track_to_src.get(id).copied()).collect();
        if src_indices.len() != chain.track_ids.len() {
            return Ok(verts);
        }
        let first_src = src_indices[0];
        let chain_island = self.query.objects()[first_src].island;
        let chain_src_set: BTreeSet<usize> = src_indices.iter().copied().collect();
        if self.has_unpinned_attachment(chain, &chain_src_set)? {
            return Ok(verts);
        }

        // Hide this chain's original segments while keeping its net membership via a zero-radius anchor.
        self.overlay.add(OVERLAY_ANCHOR_ID, Contour::capsule(verts[0], verts[0], 0.), vec![chain.layer], Some(first_src))?;
        for &src in &src_indices {
            self.overlay.remove(src)?;
        }

        let mut gloss_result: Result<(), CommandError> = Ok(());
        for pass in 0..=MAX_CHAIN_MOVES {
            yield_unit().await;
            if pass == MAX_CHAIN_MOVES && strength != Strength::Strong {
                break;
            }
            let max_span = match strength {
                Strength::Off => 0,
                Strength::Weak => 2.min(verts.len() - 1),
                Strength::Strong => (verts.len() - 1).min(MAX_PATH_POINTS),
            };
            let mut improved = false;
            'search: for span in (2..=max_span).rev() {
                if span >= verts.len() {
                    continue;
                }
                for i in 0..=(verts.len() - 1 - span) {
                    let j = i + span;
                    let (a, b) = (verts[i], verts[j]);
                    if a == b {
                        continue;
                    }
                    let old_slice = &verts[i..=j];
                    let old_len = path_len(old_slice);
                    let old_corners = j - i - 1;

                    let mut candidates: Vec<Vec<Point>> = Vec::with_capacity(3);
                    if Posture::Diagonal.allows(a, b) {
                        candidates.push(vec![a, b]);
                    }
                    for flipped in [false, true] {
                        let cand = elbow(a, b, Posture::Diagonal, flipped);
                        if cand.len() <= old_slice.len() && !candidates.contains(&cand) {
                            candidates.push(cand);
                        }
                    }

                    // Keep only candidates that strictly improve `(length, corners)` and preserve posture.
                    let mut ranked: Vec<(f64, usize, usize, Vec<Point>)> = candidates
                        .into_iter()
                        .filter_map(|cand| {
                            let cand_len = path_len(&cand);
                            let cand_corners = cand.len().saturating_sub(2);
                            let strictly_shorter = cand_len + LENGTH_EPS_NM < old_len;
                            let fewer_corners = (cand_len - old_len).abs() <= LENGTH_EPS_NM && cand_corners < old_corners;
                            if !strictly_shorter && !fewer_corners {
                                return None;
                            }
                            // Tie-break in favor of an elbow that aligns straight with an adjacent leg.
                            let mut continuity_penalty = 2usize;
                            if i > 0 && continues_straight(verts[i - 1], cand[0], cand[1]) {
                                continuity_penalty -= 1;
                            }
                            if j + 1 < verts.len() && continues_straight(cand[cand.len() - 2], cand[cand.len() - 1], verts[j + 1]) {
                                continuity_penalty -= 1;
                            }
                            Some((cand_len, cand_corners, continuity_penalty, cand))
                        })
                        .collect();
                    ranked.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.cmp(&right.1)).then(left.2.cmp(&right.2)));

                    for (_, _, _, cand) in ranked {
                        if candidate_self_intersects(&verts, i, j, &cand) || !self.homotopy_clear(chain, &chain_src_set, old_slice, &cand) {
                            continue;
                        }
                        let mut all_clear = true;
                        for leg in cand.windows(2) {
                            match self.leg_clear(chain.layer, chain.width_nm, first_src, chain_island, leg[0], leg[1]) {
                                Ok(true) => {}
                                Ok(false) => {
                                    all_clear = false;
                                    break;
                                }
                                Err(err) => {
                                    gloss_result = Err(err);
                                    break 'search;
                                }
                            }
                        }
                        if all_clear {
                            if pass == MAX_CHAIN_MOVES {
                                gloss_result = Err(CommandError::CapExceeded(format!(
                                    "strong gloss did not converge within {MAX_CHAIN_MOVES} moves in one chain; gloss fewer tracks at a time"
                                )));
                                break 'search;
                            }
                            verts.splice(i..=j, cand);
                            collapse_collinear(&mut verts);
                            improved = true;
                            break 'search;
                        }
                    }
                }
            }
            if gloss_result.is_err() || !improved {
                break;
            }
        }

        self.overlay.remove_added(OVERLAY_ANCHOR_ID)?;
        gloss_result?;
        if verts == chain.vertices {
            for src in src_indices {
                self.overlay.restore_source(src)?;
            }
            return Ok(verts);
        }

        // Publish final chain legs into the overlay so subsequent chains respect them.
        let radius = chain.width_nm as f64 / 2.;
        for leg in verts.windows(2) {
            let id = Uuid::from_u128(OVERLAY_SEGMENT_BASE | self.next_added_seq);
            self.next_added_seq += 1;
            self.overlay.add(id, Contour::capsule(leg[0], leg[1], radius), vec![chain.layer], Some(first_src))?;
            self.added_islands.insert(id, chain_island);
        }
        self.glossed_points.entry(chain.layer).or_default().extend(verts.iter().map(|p| (p.x_nm, p.y_nm)));
        Ok(verts)
    }
}

/// Apply `DELETE_TRACKS` and `RESHAPE_TRACKS` (when non-empty) inside a private transaction,
/// yielding between bounded preparation steps so cancellation stays responsive.
async fn apply_edits(
    transaction: &mut Session,
    target: BoardTarget,
    removed: &[Uuid],
    reshaped: &[(Uuid, Point, Point)],
) -> Result<(), CommandError> {
    if !removed.is_empty() {
        let params = json!({"board": target.board, "tracks": removed, "expected_revision": transaction.revision()});
        let mut job = transaction.prepare_copper_edit(DELETE_TRACKS, &params)?;
        while !job.step(64) {
            yield_unit().await;
        }
        let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("Delete preparation returned no result.".into()))?;
        transaction.commit_copper_edit(prepared)?;
    }
    if !reshaped.is_empty() {
        let entries: Vec<_> = reshaped.iter().map(|(id, start, end)| json!({"track": id, "start": start, "end": end})).collect();
        let params = json!({"board": target.board, "tracks": entries, "expected_revision": transaction.revision()});
        let mut job = transaction.prepare_copper_edit(RESHAPE_TRACKS, &params)?;
        while !job.step(64) {
            yield_unit().await;
        }
        let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("Reshape preparation returned no result.".into()))?;
        transaction.commit_copper_edit(prepared)?;
    }
    Ok(())
}

/// Run collinear/duplicate merge on `active` inside `transaction`, yielding between bounded steps.
async fn apply_merge_pass(transaction: &mut Session, target: BoardTarget, active: &mut BTreeSet<Uuid>) -> Result<(), CommandError> {
    if active.is_empty() {
        return Ok(());
    }
    let params = json!({"board":target.board,"expected_revision":transaction.revision(),"tracks":active});
    let mut job = transaction.prepare_copper_edit(MERGE_TRACKS, &params)?;
    while !job.step(64) {
        yield_unit().await;
    }
    let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("Merge preparation returned no result.".into()))?;
    let merged = transaction
        .commit_copper_edit_with_report(prepared)?
        .1
        .ok_or_else(|| CommandError::Unavailable("Merge preparation returned no report.".into()))?;
    let removed: Vec<Uuid> = serde_json::from_value(merged["merge_tracks"]["removed"].clone())
        .map_err(|error| CommandError::Unavailable(format!("Invalid merge result: {error}")))?;
    for id in removed {
        active.remove(&id);
    }
    Ok(())
}

/// Try each chain once in deterministic order on the current transaction snapshot. The
/// shared overlay preserves clearance against earlier replacements in this sweep. Apply the
/// planned edits and final merge only to the private transaction; return whether it changed.
async fn apply_gloss_sweep(
    transaction: &mut Session,
    target: BoardTarget,
    active: &mut BTreeSet<Uuid>,
    strength: Strength,
) -> Result<bool, CommandError> {
    let source = transaction.copper_preparation(target)?.source().clone();
    let mut prep = crate::board::clearance::preparation::Preparation::new(source);
    let query = loop {
        if let Some(query) = prep.step(64)? {
            break query;
        }
        yield_unit().await;
    };
    let snapshot = transaction.snapshot().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
    let (mut removed, mut reshaped) = {
        let view = snapshot.board_view(target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let chains = decompose_chains(view, active).await;
        let mut ctx = GlossContext::new(&query, view).await;
        let mut removed = Vec::new();
        let mut reshaped = Vec::new();
        for chain in &chains {
            yield_unit().await;
            let final_verts = ctx.gloss_chain(chain, strength).await?;
            if final_verts == chain.vertices {
                continue;
            }
            let mut pool = chain.track_ids.clone();
            pool.sort();
            let new_count = final_verts.len().saturating_sub(1);
            for idx in 0..new_count {
                let id = pool[idx];
                let (start, end) = (final_verts[idx], final_verts[idx + 1]);
                if let Ok(pos) = view.tracks().binary_search_by_key(&id, |t| t.id) {
                    let cur = &view.tracks()[pos];
                    if cur.start != start || cur.end != end {
                        reshaped.push((id, start, end));
                    }
                }
            }
            removed.extend_from_slice(&pool[new_count..]);
        }
        (removed, reshaped)
    };
    if removed.is_empty() && reshaped.is_empty() {
        return Ok(false);
    }
    removed.sort();
    reshaped.sort_by_key(|(id, ..)| *id);
    apply_edits(transaction, target, &removed, &reshaped).await?;
    for id in &removed {
        active.remove(id);
    }
    apply_merge_pass(transaction, target, active).await?;
    // The caller publishes one edit. No intermediate board needs to stay in private undo.
    transaction.undo.clear();
    Ok(true)
}

/// Plan and validate pull-tight track glossing against an immutable board snapshot without
/// mutating live state. Yields across selection validation, chain decomposition, sweeps,
/// private edits, and report sizing so worker cancellation stays responsive.
async fn prepare(
    snapshot: &Arc<Project>,
    target: BoardTarget,
    revision: u64,
    history_root_revision: u64,
    params: &Value,
    report_budget: usize,
    sweep_limit: usize,
) -> Result<PreparedGloss, CommandError> {
    let scope = params.get("scope").and_then(Value::as_str).unwrap_or("selected");
    if !SCOPE_NAMES.contains(&scope) {
        return Err(CommandError::InvalidParams("scope must be selected".into()));
    }
    let strength = Strength::parse(params.get("strength").and_then(Value::as_str))?;
    let dry_run = params["dry_run"].as_bool().unwrap_or(false);

    let (selected, locked, original_tracks, length_before_nm, corners_before) = {
        let view = snapshot.board_view(target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let selected = selected_ids(params, view.tracks()).await?;
        if selected.is_empty() {
            return Err(CommandError::InvalidParams("name at least one track to gloss".into()));
        }
        let mut locked = Vec::new();
        let mut unlocked = BTreeSet::new();
        let mut original_tracks = BTreeMap::new();
        for (index, track) in view.tracks().iter().enumerate() {
            if index & 63 == 0 {
                yield_unit().await;
            }
            if !selected.contains(&track.id) {
                continue;
            }
            if track.locked {
                locked.push(track.id);
            } else {
                unlocked.insert(track.id);
                original_tracks.insert(track.id, track.clone());
            }
        }
        let length_before_nm = total_length_nm(view, &unlocked);
        let corners_before: usize = decompose_chains(view, &unlocked).await.iter().map(|c| c.vertices.len().saturating_sub(2)).sum();
        (unlocked, locked, original_tracks, length_before_nm, corners_before)
    };

    let mut transaction = Session { project: Some(snapshot.clone()), revision, history_root_revision, ..Session::default() };
    let mut active = selected.clone();

    // Step 1: clean up collinear and stacked duplicate segments first.
    apply_merge_pass(&mut transaction, target, &mut active).await?;

    // Strong gloss needs a no-change sweep, not just a fixed point for each chain in
    // isolation. Rebuild chains and clearance from the actual surviving tracks so a
    // chain blocked earlier can use clearance opened by a later chain or merge.
    match strength {
        Strength::Off => {}
        Strength::Weak if !active.is_empty() => {
            apply_gloss_sweep(&mut transaction, target, &mut active, strength).await?;
        }
        Strength::Strong => {
            let mut stable = active.is_empty();
            for _ in 0..sweep_limit {
                yield_unit().await;
                if stable || !apply_gloss_sweep(&mut transaction, target, &mut active, strength).await? {
                    stable = true;
                    break;
                }
            }
            if !stable {
                return Err(CommandError::CapExceeded(format!(
                    "strong gloss did not converge within {sweep_limit} sweeps; gloss fewer tracks at a time"
                )));
            }
        }
        Strength::Weak => {}
    }

    // Compute the unified before/after diff against the original snapshot.
    let tx_snapshot = transaction.snapshot().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
    let (before, after, removed, reshaped_ids, length_after_nm, corners_after) = {
        let tx_view = tx_snapshot.board_view(target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let mut before = Vec::new();
        let mut after = Vec::new();
        let mut removed = Vec::new();
        let mut reshaped_ids = Vec::new();
        for (index, (id, orig)) in original_tracks.iter().enumerate() {
            if index & 63 == 0 {
                yield_unit().await;
            }
            match tx_view.tracks().binary_search_by_key(id, |t| t.id) {
                Ok(pos) => {
                    let cur = &tx_view.tracks()[pos];
                    if cur != orig {
                        before.push(orig.clone());
                        after.push(cur.clone());
                        reshaped_ids.push(*id);
                    }
                }
                Err(_) => {
                    before.push(orig.clone());
                    removed.push(*id);
                }
            }
        }
        let length_after_nm = total_length_nm(tx_view, &active);
        let corners_after: usize = decompose_chains(tx_view, &active).await.iter().map(|c| c.vertices.len().saturating_sub(2)).sum();
        (before, after, removed, reshaped_ids, length_after_nm, corners_after)
    };

    let changed = !removed.is_empty() || !after.is_empty();
    let report = json!({
        "board": target.board,
        "scope": scope,
        "strength": strength.as_str(),
        "before": before.iter().map(Track::inspect).collect::<Vec<_>>(),
        "after": after.iter().map(Track::inspect).collect::<Vec<_>>(),
        "removed": removed,
        "reshaped": reshaped_ids,
        "locked": locked,
        "length_before_nm": length_before_nm,
        "length_after_nm": length_after_nm,
        "corners_before": corners_before,
        "corners_after": corners_after,
        "changed": changed,
        "dry_run": dry_run,
    });
    yield_unit().await;
    if !report_fits(&report, report_budget) {
        return Err(CommandError::CapExceeded(format!("the gloss report would exceed {report_budget} bytes; gloss fewer tracks at a time")));
    }
    let envelope = json!({"revision": revision, "gloss_tracks": report});
    let candidate = (changed && !dry_run).then(|| (*tx_snapshot).clone());
    Ok(PreparedGloss { candidate, report: envelope, dry_run })
}

impl Session {
    /// Pull-tight gloss addressed track segments in the same homotopy class, or report the
    /// full diff on a dry run. Applies all deletions and reshapes through the shared
    /// preparation job and publishes one undo step. With nothing to change, revision and
    /// history stay intact. Reports exceeding [`GLOSS_REPORT_MAX_BYTES`] are refused with
    /// `cap_exceeded` before anything changes, for dry runs and applied glosses alike.
    pub(crate) fn gloss_tracks(&mut self, params: &Value) -> Result<Value, CommandError> {
        self.gloss_tracks_within(params, GLOSS_REPORT_MAX_BYTES)
    }

    /// [`Self::gloss_tracks`] with an explicit report byte budget.
    pub(crate) fn gloss_tracks_within(&mut self, params: &Value, report_budget: usize) -> Result<Value, CommandError> {
        self.gloss_tracks_with_limits(params, report_budget, MAX_STRONG_SWEEPS)
    }

    /// Strong gloss also requires a stable sweep within `sweep_limit`; exhausting that budget
    /// returns `cap_exceeded` without changing the live board or its undo history.
    pub(super) fn gloss_tracks_with_limits(&mut self, params: &Value, report_budget: usize, sweep_limit: usize) -> Result<Value, CommandError> {
        let mut job = self.prepare_gloss_tracks_with_limits(params, report_budget, sweep_limit)?;
        while !job.step(1024) {}
        let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("Gloss preparation returned no result.".into()))?;
        self.commit_copper_edit_with_report(prepared)?.1.ok_or_else(|| CommandError::Unavailable("Gloss preparation returned no report.".into()))
    }
}
