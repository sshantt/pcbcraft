//! Optional minimum connection width and copper sliver checks shared by the synchronous
//! checker and the resumable DRC job.
//!
//! Both rules inspect the actual finished copper geometry on each copper layer: pads (including
//! shaped and compound pads), tracks, circular arcs, vias, net-tie artwork and retained filled
//! zone copper. Connected same-net copper on each layer is united analytically and tested by
//! morphological opening at half the rule limit:
//! - A component removed by opening that bridges two or more contacts on the opened body (or
//!   connects an otherwise-detached pad or via to that body) is a connection narrowing. Its
//!   exact minimum width is the shortest distance between its opposite free copper walls, and
//!   its marker sits at the midpoint of that narrowest throat.
//! - An isolated copper island with no part as wide as the sliver limit, or a single-contact
//!   protruding copper wedge/finger extending further than the sliver limit beyond the opened
//!   body, is a copper sliver. Normal rectangular (90°), chamfered (135°) and 45° corners
//!   never protrude far enough to trigger it.
//!
//! A unit visits one record, pair or edge, or invokes one indivisible planar operation.
//! Kernel operations (including bounds, offsets and booleans) are not time-sliced internally;
//! the quota bounds calls, not their running time. Both hosts poll the same continuation.

use super::{Findings, Kind, Point, Violation, mm};
use crate::board::{
    clearance::{BoardGeometry, ObjectKind},
    fill::Fill,
    geometry::Contour,
    rules::CopperFeatures,
    setup::LayerPurpose,
    user_artwork::CopperOwner,
    view::BoardView,
    work::{Source, yield_unit},
};
use pcbcraft_geometry::planar::{Boundary, Edge, Operation, Regions};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    f64::consts::TAU,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Waker},
};
use uuid::Uuid;

/// How much smaller each retry of a degenerate kernel opening makes the radius.
const OPENING_RETRY_STEP_NM: i64 = 1_000;
/// How many smaller radii are attempted before accepting an opening refusal.
const OPENING_RETRIES: i64 = 3;
/// Distance tolerance (in nanometres) for classifying a boundary edge of `R \ O` as lying on `∂O`.
const CONTACT_TOL_NM: f64 = 25.0;
/// Boundary-gap threshold (in nanometres) for attributing a member piece to an offending feature.
const ATTRIBUTION_GAP_NM: f64 = 100.0;
/// Binary-search erosion steps for the initial medial sample (not a clearance proof).
const SLIVER_SEARCH_STEPS: u8 = 10;
/// Tolerance (in nanometres) for strict `< limit` comparisons to avoid round-off false positives.
const WIDTH_TOL_NM: f64 = 0.5;

/// Source identity of one copper piece on a layer.
enum PieceSource {
    /// Non-mechanical copper object from [`BoardGeometry::items`].
    Item(usize),
    /// Authored footprint net-tie copper polygon.
    NetTie(usize),
    /// Retained island `(zone_index, island_index)` from [`Fill::zones`].
    ZoneIsland { zone_id: Uuid, zone_idx: usize, island_idx: usize },
}

/// One copper piece on the active layer, with its bounding box and physical-island key.
struct Piece {
    source: PieceSource,
    bounds: [f64; 4],
    /// Physical copper island ID for `Item` pieces (used to skip non-touching foreign nets).
    item_island: Option<usize>,
}

/// Converted planar geometry of one member in the active cluster.
struct MemberRegion {
    name: String,
    region: Regions,
    bounds: [f64; 4],
    pad_or_via_anchor: Option<[f64; 2]>,
}

/// A connected component of `R \ O` waiting to be classified and measured.
struct DiffCandidate {
    component: Regions,
}

struct OpenedIsland {
    opened: Regions,
    opened_islands: Vec<Regions>,
    diff: Vec<DiffCandidate>,
}

/// Net-tie copper artwork collected once per check when any footprint defines net ties.
struct NetTieArtwork {
    layer: Uuid,
    owner: String,
    points: Vec<[i64; 2]>,
    bounds: [f64; 4],
}

/// The future owns the job's inputs across suspensions. Return them rather than destroying
/// the whole board geometry in the final poll.
type ResultState = (BoardGeometry, Findings);
pub(super) struct CopperFeatureCheck {
    task: Pin<Box<dyn Future<Output = ResultState> + Send>>,
    layers: usize,
    completed: Arc<AtomicUsize>,
}

impl CopperFeatureCheck {
    pub(super) fn new(
        source: &Source,
        geometry: BoardGeometry,
        fill: Option<Arc<Fill>>,
        mut found: Findings,
        projection: crate::board::view::ProjectionIndex,
    ) -> Self {
        let snapshot = source.snapshot.clone();
        let target = source.target;
        let rules = source.effective.copper_features;
        let layers = snapshot.board_view(target).map_or(0, |v| v.layers().into_iter().filter(|l| l.purpose == LayerPurpose::Copper).count());
        let completed = Arc::new(AtomicUsize::new(0));
        let progress = completed.clone();
        let task = Box::pin(async move {
            if let Some(view) = snapshot.board_view(target) {
                inspect(view, rules, &geometry, fill.as_deref(), &mut found, &progress, projection).await;
            }
            (geometry, found)
        });
        Self { task, layers, completed }
    }
    pub(super) fn len(&self) -> usize {
        self.layers.max(1)
    }
    pub(super) fn done(&self) -> usize {
        self.completed.load(Ordering::Relaxed)
    }
    pub(super) fn step(&mut self, budget: usize) -> Option<ResultState> {
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..budget {
            if let std::task::Poll::Ready(result) = self.task.as_mut().poll(&mut cx) {
                return Some(result);
            }
        }
        None
    }
}

pub(super) fn check(view: BoardView<'_>, rules: CopperFeatures, geometry: &BoardGeometry, fill: Option<&Fill>, found: &mut Findings) {
    let completed = AtomicUsize::new(0);
    let mut task = std::pin::pin!(inspect(view, rules, geometry, fill, found, &completed, Default::default()));
    let mut cx = Context::from_waker(Waker::noop());
    while task.as_mut().poll(&mut cx).is_pending() {}
}

async fn inspect(
    view: BoardView<'_>,
    rules: CopperFeatures,
    geometry: &BoardGeometry,
    fill: Option<&Fill>,
    found: &mut Findings,
    completed: &AtomicUsize,
    projection: crate::board::view::ProjectionIndex,
) {
    let conn = rules.min_connection_width_nm.filter(|&n| n > 0);
    let sliver = rules.min_copper_sliver_nm.filter(|&n| n > 0);
    let Some(max_limit) = conn.max(sliver) else { return };
    let mut ties = collect_net_ties(view, projection).await;
    for layer in view.layers() {
        yield_unit().await;
        if layer.purpose != LayerPurpose::Copper {
            continue;
        }
        let mut pieces = Vec::new();
        for (idx, item) in geometry.items.iter().enumerate() {
            yield_unit().await;
            if !item.mechanical && item.layers.contains(&layer.id) {
                pieces.push(Piece { source: PieceSource::Item(idx), bounds: item.contour.bounds(), item_island: Some(item.island) });
            }
        }
        if let Some(fill) = fill {
            for (zone_idx, z) in fill.zones.iter().enumerate() {
                yield_unit().await;
                if z.layer != layer.id {
                    continue;
                }
                for (island_idx, island) in z.islands.iter().enumerate() {
                    yield_unit().await;
                    if let Some(bounds) = island.region.bounds_nm() {
                        pieces.push(Piece { source: PieceSource::ZoneIsland { zone_id: z.id, zone_idx, island_idx }, bounds, item_island: None });
                    }
                }
            }
        }
        for (i, tie) in ties.iter().enumerate() {
            yield_unit().await;
            if tie.layer == layer.id {
                pieces.push(Piece { source: PieceSource::NetTie(i), bounds: tie.bounds, item_island: None });
            }
        }
        let mut groups = clusters(pieces, fill).await;
        while let Some((_, group)) = groups.pop_first() {
            yield_unit().await;
            if let [Piece { source: PieceSource::Item(idx), .. }] = group.as_slice()
                && let Some(width) = simple_convex_min_width(&geometry.items[*idx].contour)
                && width + WIDTH_TOL_NM >= max_limit as f64
            {
                continue;
            }
            let mut members = Vec::new();
            let mut queue = VecDeque::new();
            for piece in group {
                yield_unit().await;
                if let Some(member) = convert_piece(&piece, geometry, fill, &ties).await {
                    yield_unit().await;
                    queue.push_back(member.region.clone());
                    members.push(member);
                }
            }
            while let Some(a) = queue.pop_front() {
                yield_unit().await;
                let mut fallback = None;
                if let Some(b) = queue.pop_front() {
                    match a.boolean(&b, Operation::Union) {
                        Ok(united) => {
                            queue.push_back(united);
                            continue;
                        }
                        Err(_) => fallback = Some(b),
                    }
                }
                for region in std::iter::once(a).chain(fallback) {
                    yield_unit().await;
                    for island in region.islands() {
                        yield_unit().await;
                        inspect_island(&island, &members, conn, sliver, &layer.name, found).await;
                        yield_unit().await;
                    }
                }
            }
            while members.pop().is_some() {
                yield_unit().await;
            }
        }
        completed.fetch_add(1, Ordering::Relaxed);
    }
    while ties.pop().is_some() {
        yield_unit().await;
    }
}

/// Sweep by lower X, retaining the range cursor across suspensions. The integer key is
/// rounded outwards; the exact two-axis envelope test still decides each pair.
async fn clusters(pieces: Vec<Piece>, fill: Option<&Fill>) -> BTreeMap<usize, Vec<Piece>> {
    let mut order = BTreeSet::new();
    let mut parent = Vec::with_capacity(pieces.len());
    for (i, p) in pieces.iter().enumerate() {
        yield_unit().await;
        order.insert((p.bounds[0].floor() as i64, i));
        parent.push(i);
    }
    while let Some((_, i)) = order.pop_first() {
        yield_unit().await;
        let p = &pieces[i];
        for &(_, j) in order.range(..=(((p.bounds[2] + 1.0).floor() as i64), usize::MAX)) {
            #[cfg(test)]
            PAIR_VISITS.update(|n| n + 1);
            yield_unit().await;
            let q = &pieces[j];
            if boxes_within(p.bounds, q.bounds, 1.0) && pieces_may_connect(p, q, fill).await {
                let a = uf_find(&mut parent, i).await;
                let b = uf_find(&mut parent, j).await;
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups = BTreeMap::new();
    for (i, p) in pieces.into_iter().enumerate() {
        yield_unit().await;
        let root = uf_find(&mut parent, i).await;
        groups.entry(root).or_insert_with(Vec::new).push(p);
    }
    groups
}

#[cfg(test)]
thread_local! {
    static PAIR_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[test]
fn dense_overlap_visits_at_most_one_pair_per_poll() {
    let pieces = (0..65).map(|i| Piece { source: PieceSource::Item(i), bounds: [0., 0., 10., 10.], item_island: Some(0) }).collect();
    let mut task = std::pin::pin!(clusters(pieces, None));
    let mut cx = Context::from_waker(Waker::noop());
    PAIR_VISITS.set(0);
    loop {
        let before = PAIR_VISITS.get();
        let result = task.as_mut().poll(&mut cx);
        assert!(PAIR_VISITS.get() - before <= 1);
        if let std::task::Poll::Ready(groups) = result {
            assert_eq!(groups[&0].len(), 65);
            assert_eq!(PAIR_VISITS.get(), 65 * 64 / 2);
            break;
        }
    }
}

async fn inspect_island(island: &Regions, members: &[MemberRegion], conn: Option<i64>, sliver: Option<i64>, layer: &str, found: &mut Findings) {
    let mut markers = Vec::new();
    let mut reported_regions = Vec::new();
    let mut conn_primary_empty = false;
    let mut conn_primary_large_diff = false;
    let mut conn_fallback_non_empty = false;
    let mut conn_probe_failed = false;

    // Run primary and standard recovery openings first. Suppress duplicates locally,
    // not across the island: another bridge on the same island may need a smaller probe.
    let probes = [(conn, false), (sliver.filter(|_| sliver != conn), false), (conn, true)];
    for (limit, recover_contacts) in probes {
        let Some(limit) = limit else { continue };
        yield_unit().await;
        let primary_radius = opening_radius(limit);
        let radius = if recover_contacts { primary_radius - OPENING_RETRY_STEP_NM.min(primary_radius / 2) } else { primary_radius };
        let Some(mut result) = open_and_diff(island, radius, OPENING_RETRIES).await else {
            if conn == Some(limit) {
                conn_probe_failed = true;
            }
            continue;
        };
        let opened = &result.opened;
        if conn == Some(limit) {
            if !recover_contacts {
                conn_primary_empty = opened.is_empty();
            } else {
                conn_fallback_non_empty = !opened.is_empty();
            }
            for d in &result.diff {
                yield_unit().await;
                let candidate = &d.component;
                if !recover_contacts
                    && !conn_primary_large_diff
                    && candidate.bounds_nm().is_some_and(|b| b[2] - b[0] + 1.0 >= limit as f64 && b[3] - b[1] + 1.0 >= limit as f64)
                {
                    conn_primary_large_diff = true;
                }
                if let Some((width, at)) = measure_neck(island, opened, &result.opened_islands, candidate, members, limit).await {
                    if is_duplicate_marker(candidate, &markers).await {
                        continue;
                    }
                    markers.push([at.x_nm as f64, at.y_nm as f64]);
                    reported_regions.push(candidate.clone());
                    let items = attribute_items(candidate, members).await;
                    publish(
                        found,
                        Violation {
                            kind: Kind::ConnectionWidth,
                            message: format!("Copper connection width {} on {layer} is below the {} rule", mm(width), mm(limit as f64)),
                            at,
                            items,
                            nets: Vec::new(),
                        },
                    )
                    .await;
                }
            }
        }
        if !recover_contacts && sliver == Some(limit) {
            let isolated = opened.is_empty();
            let targets = isolated.then_some(island).into_iter().chain(result.diff.iter().map(|d| &d.component));
            for target in targets {
                yield_unit().await;
                if !isolated && !is_protruding_sliver(opened, &result.opened_islands, target, members, limit).await {
                    continue;
                }
                if let Some((width, at)) = measure_sliver(island, target, (!isolated).then_some(opened), limit).await {
                    let items = attribute_items(target, members).await;
                    publish(
                        found,
                        Violation {
                            kind: Kind::CopperSliver,
                            message: format!("Copper sliver width {} on {layer} is below the {} rule", mm(width), mm(limit as f64)),
                            at,
                            items,
                            nets: Vec::new(),
                        },
                    )
                    .await;
                }
            }
        }
        while result.diff.pop().is_some() {
            yield_unit().await;
        }
        while result.opened_islands.pop().is_some() {
            yield_unit().await;
        }
    }

    if let Some(limit) = conn {
        let primary_radius = opening_radius(limit);
        let fallback_radius = primary_radius - OPENING_RETRY_STEP_NM.min(primary_radius / 2);
        let max_inner = (limit - 1) / 2;
        // Near-limit bridges (>= 2 nm below limit) between legal-width shoulders of any shape
        // (circular pads/vias, 45° tracks, beveled/stepped pours) separate cleanly under whole-nm
        // openings strictly between bridge half-width and limit / 2.
        if conn_fallback_non_empty && (conn_primary_empty || conn_primary_large_diff) && max_inner > fallback_radius {
            let mut prev = i64::MAX;
            for offset in [0_i64, 9, 49, 249] {
                let radius = max_inner - offset;
                if radius <= fallback_radius || radius >= prev {
                    continue;
                }
                prev = radius;
                yield_unit().await;
                let Some(mut result) = open_and_diff(island, radius, 0).await else {
                    conn_probe_failed = true;
                    continue;
                };
                let opened = &result.opened;
                for d in &result.diff {
                    yield_unit().await;
                    let candidate = &d.component;
                    if let Some((width, at)) = measure_neck(island, opened, &result.opened_islands, candidate, members, limit).await {
                        if is_duplicate_marker(candidate, &markers).await {
                            continue;
                        }
                        markers.push([at.x_nm as f64, at.y_nm as f64]);
                        reported_regions.push(candidate.clone());
                        let items = attribute_items(candidate, members).await;
                        publish(
                            found,
                            Violation {
                                kind: Kind::ConnectionWidth,
                                message: format!("Copper connection width {} on {layer} is below the {} rule", mm(width), mm(limit as f64)),
                                at,
                                items,
                                nets: Vec::new(),
                            },
                        )
                        .await;
                    }
                }
                while result.diff.pop().is_some() {
                    yield_unit().await;
                }
                while result.opened_islands.pop().is_some() {
                    yield_unit().await;
                }
            }
        }

        // Sub-nanometre shortfalls (e.g. 149999 nm under 150000 nm) or cores near kernel tolerance
        // cannot be separated by a whole-nanometre opening; inspect opposing straight walls
        // directly while requiring continuous copper into legal shoulders at both ends.
        let maybe_collapsed = conn_probe_failed
            || conn_primary_large_diff
            || (conn_primary_empty && (conn_fallback_non_empty || fallback_radius >= limit / 2 || fallback_radius <= 0));
        if maybe_collapsed {
            let min_width = if conn_probe_failed { WIDTH_TOL_NM } else { (2 * fallback_radius).max(0) as f64 };
            let ctx = StraightNeckContext { island, members, limit, min_width, layer, reported_regions: &reported_regions };
            straight_necks(&ctx, found, &mut markers).await;
        }
    }

    while reported_regions.pop().is_some() {
        yield_unit().await;
    }
}

async fn is_duplicate_marker(candidate: &Regions, markers: &[[f64; 2]]) -> bool {
    for &marker in markers {
        yield_unit().await;
        if candidate.signed_point_margin_nm(marker).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM) {
            return true;
        }
    }
    false
}

struct StraightNeckContext<'a> {
    island: &'a Regions,
    members: &'a [MemberRegion],
    limit: i64,
    min_width: f64,
    layer: &'a str,
    reported_regions: &'a [Regions],
}

struct ShoulderProbe {
    end: [f64; 2],
    dir: [f64; 2],
    axis: [f64; 2],
    radius: f64,
    travel: f64,
}

/// Test opposing straight walls when whole-nanometre openings cannot separate a near-limit
/// bridge from legal-width shoulders. Each end must connect continuously through island copper
/// to a legal shoulder disk on the outgoing side of the throat, rejecting dead-end stubs,
/// air-gap jumps, and free tips.
async fn straight_necks(ctx: &StraightNeckContext<'_>, found: &mut Findings, markers: &mut Vec<[f64; 2]>) {
    yield_unit().await;
    let Ok(boundaries) = ctx.island.boundaries() else { return };
    let limit = ctx.limit as f64;
    let radius = limit / 2.0;
    let mut lines = Vec::new();
    let mut shoulder_centers = Vec::new();
    for boundary in &boundaries {
        yield_unit().await;
        for edges in std::iter::once(&boundary.outer).chain(&boundary.holes) {
            yield_unit().await;
            for edge in GeomEdge::from_boundary_loop(edges) {
                yield_unit().await;
                match edge {
                    GeomEdge::Line(a, b) => lines.push((a, b)),
                    GeomEdge::Arc { center, radius: r, .. } if r + 1e-6 >= radius => {
                        yield_unit().await;
                        if ctx.island.signed_point_margin_nm(center).ok().flatten().is_some_and(|m| -m + 1e-6 >= radius) {
                            shoulder_centers.push(center);
                        }
                    }
                    GeomEdge::Arc { .. } => {}
                }
            }
        }
    }
    // Pre-collect legal shoulder disk centers from opposing parallel walls (handles rotated
    // tracks, beveled pours and stepped shoulders without re-scanning per throat).
    for i in 0..lines.len() {
        yield_unit().await;
        let (a, b) = lines[i];
        let ab = sub(b, a);
        let len = hypot(ab);
        if len <= 1e-9 {
            continue;
        }
        let u = [ab[0] / len, ab[1] / len];
        for &(c, d) in &lines[i + 1..] {
            yield_unit().await;
            let cd = sub(d, c);
            let cd_len = hypot(cd);
            if cd_len <= 1e-9 || dot(ab, cd) >= 0.0 || cross(ab, cd).abs() > 1e-6 * len.min(cd_len) {
                continue;
            }
            let lo = dot(sub(d, a), u).max(0.0);
            let hi = dot(sub(c, a), u).min(len);
            let gap = cross(u, sub(c, a));
            if hi <= lo || gap.abs() + 1e-6 < limit {
                continue;
            }
            let at = |along: f64| [a[0] + u[0] * along - u[1] * (gap * 0.5), a[1] + u[1] * along + u[0] * (gap * 0.5)];
            let candidates = if hi - lo >= 2.0 * radius {
                [Some(at((lo + hi) * 0.5)), Some(at(lo + radius)), Some(at(hi - radius))]
            } else {
                [Some(at((lo + hi) * 0.5)), None, None]
            };
            for cand in candidates.into_iter().flatten() {
                yield_unit().await;
                if ctx.island.signed_point_margin_nm(cand).ok().flatten().is_some_and(|m| -m + 1e-6 >= radius) {
                    shoulder_centers.push(cand);
                }
            }
        }
    }
    for i in 0..lines.len() {
        yield_unit().await;
        let (a, b) = lines[i];
        for &(c, d) in &lines[i + 1..] {
            yield_unit().await;
            let Some((width, mid)) = straight_throat(ctx, &boundaries, &shoulder_centers, (a, b), (c, d), markers).await else { continue };
            let mut names = BTreeSet::new();
            for member in ctx.members {
                yield_unit().await;
                if member.region.signed_point_margin_nm(mid).ok().flatten().is_some_and(|m| m <= ATTRIBUTION_GAP_NM) {
                    names.insert(member.name.clone());
                }
            }
            let mut items = Vec::new();
            while let Some(name) = names.pop_first() {
                yield_unit().await;
                items.push(name);
            }
            markers.push(mid);
            publish(
                found,
                Violation {
                    kind: Kind::ConnectionWidth,
                    message: format!("Copper connection width {} on {} is below the {} rule", mm(width), ctx.layer, mm(limit)),
                    at: point_round(mid),
                    items,
                    nets: Vec::new(),
                },
            )
            .await;
        }
    }
    while shoulder_centers.pop().is_some() {
        yield_unit().await;
    }
    while lines.pop().is_some() {
        yield_unit().await;
    }
    release_boundaries(boundaries).await;
}

async fn straight_throat(
    ctx: &StraightNeckContext<'_>,
    boundaries: &[Boundary],
    shoulder_centers: &[[f64; 2]],
    (a, b): ([f64; 2], [f64; 2]),
    (c, d): ([f64; 2], [f64; 2]),
    markers: &[[f64; 2]],
) -> Option<(f64, [f64; 2])> {
    let limit = ctx.limit as f64;
    let ab = sub(b, a);
    let cd = sub(d, c);
    let len = hypot(ab);
    let cd_len = hypot(cd);
    if len <= 1e-9 || cd_len <= 1e-9 || dot(ab, cd) >= 0.0 || cross(ab, cd).abs() > 1e-6 * len.min(cd_len) {
        return None;
    }
    let u = [ab[0] / len, ab[1] / len];
    let lo = dot(sub(d, a), u).max(0.0);
    let hi = dot(sub(c, a), u).min(len);
    let gap = cross(u, sub(c, a));
    let width = gap.abs();
    if hi <= lo || width <= ctx.min_width || width <= WIDTH_TOL_NM || width + WIDTH_TOL_NM >= limit {
        return None;
    }
    let point = |along: f64, across: f64| [a[0] + u[0] * along - u[1] * across, a[1] + u[1] * along + u[0] * across];
    let mid = point((lo + hi) / 2.0, gap / 2.0);
    for &marker in markers {
        yield_unit().await;
        let along = dot(sub(marker, a), u);
        let across = cross(u, sub(marker, a));
        if along >= lo - CONTACT_TOL_NM && along <= hi + CONTACT_TOL_NM && (across - gap * 0.5).abs() <= width * 0.5 + CONTACT_TOL_NM {
            return None;
        }
    }
    for region in ctx.reported_regions {
        yield_unit().await;
        if region.signed_point_margin_nm(mid).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM) {
            return None;
        }
    }
    yield_unit().await;
    if -ctx.island.signed_point_margin_nm(mid).ok()?? + 1e-6 < width / 2.0 {
        return None;
    }
    let radius = limit / 2.0;
    let axis = [-u[1], u[0]];
    let ends = [(point(lo, gap / 2.0), [-u[0], -u[1]]), (point(hi, gap / 2.0), u)];
    for (end, dir) in ends {
        let probe = ShoulderProbe { end, dir, axis, radius, travel: radius - width / 2.0 };
        if !connected_shoulder_fits(ctx.island, boundaries, shoulder_centers, &probe).await {
            return None;
        }
    }
    Some((width, mid))
}

/// Find a legal shoulder disk (`clearance >= radius`) on the outgoing side of `probe.end`
/// connected continuously through `island` copper without crossing air or cutouts.
async fn connected_shoulder_fits(island: &Regions, boundaries: &[Boundary], shoulder_centers: &[[f64; 2]], probe: &ShoulderProbe) -> bool {
    let plane_origin = [probe.end[0] + probe.dir[0] * probe.radius, probe.end[1] + probe.dir[1] * probe.radius];
    if shoulder_fits_on_plane(island, boundaries, probe, plane_origin, probe.travel).await {
        return true;
    }
    for &center in shoulder_centers {
        yield_unit().await;
        if dot(sub(center, probe.end), probe.dir) > 1e-6 && segment_inside_island(island, boundaries, probe.end, center).await {
            return true;
        }
    }
    if let Some(s_hit) = ray_first_hit(boundaries, probe.end, probe.dir).await
        && s_hit > probe.radius + 1e-6
    {
        for s in [s_hit * 0.5, s_hit - probe.radius] {
            let p = [probe.end[0] + probe.dir[0] * s, probe.end[1] + probe.dir[1] * s];
            yield_unit().await;
            if island.signed_point_margin_nm(p).ok().flatten().is_some_and(|m| -m + 1e-6 >= probe.radius)
                && segment_inside_island(island, boundaries, probe.end, p).await
            {
                return true;
            }
        }
        let far_origin = [probe.end[0] + probe.dir[0] * (s_hit - probe.radius), probe.end[1] + probe.dir[1] * (s_hit - probe.radius)];
        if shoulder_fits_on_plane(island, boundaries, probe, far_origin, probe.radius).await {
            return true;
        }
    }
    false
}

/// Slide the disk transversely on one plane while its projection still covers the throat. If
/// neither extreme fits, a feasible interval (even a single point) must end at a tangency to a
/// line, arc or vertex. Every accepted disk must also connect continuously through copper to `probe.end`.
async fn shoulder_fits_on_plane(island: &Regions, boundaries: &[Boundary], probe: &ShoulderProbe, origin: [f64; 2], travel: f64) -> bool {
    let (end, axis, radius) = (probe.end, probe.axis, probe.radius);
    let candidate = |t: f64| -> Option<[f64; 2]> {
        if t.abs() > travel + 1e-6 {
            return None;
        }
        let p = [origin[0] + axis[0] * t, origin[1] + axis[1] * t];
        island.signed_point_margin_nm(p).ok().flatten().is_some_and(|m| -m + 1e-6 >= radius).then_some(p)
    };
    for t in [0.0, -travel, travel] {
        yield_unit().await;
        if let Some(p) = candidate(t)
            && segment_inside_island(island, boundaries, end, p).await
        {
            return true;
        }
    }
    let circle = |center, r: f64| {
        let delta = sub(center, origin);
        let h = cross(axis, delta).abs();
        if h > r + 1e-6 {
            return None;
        }
        let half = ((r - h) * (r + h)).max(0.0).sqrt();
        Some([dot(axis, delta) - half, dot(axis, delta) + half])
    };
    for boundary in boundaries {
        yield_unit().await;
        for edges in std::iter::once(&boundary.outer).chain(&boundary.holes) {
            yield_unit().await;
            for edge in GeomEdge::from_boundary_loop(edges) {
                yield_unit().await;
                // Each vertex occurs once as the start of an edge in this closed loop.
                let vertex = circle(edge.start(), radius);
                let offsets = match edge {
                    GeomEdge::Line(a, b) => {
                        let v = sub(b, a);
                        let slope = cross(v, axis);
                        let tangent = (slope != 0.0).then(|| {
                            let offset = cross(v, sub(a, origin));
                            let distance = radius * hypot(v);
                            [(offset - distance) / slope, (offset + distance) / slope]
                        });
                        [vertex, tangent, None]
                    }
                    GeomEdge::Arc { center, radius: r, .. } => [vertex, circle(center, r + radius), circle(center, (r - radius).abs())],
                };
                for t in offsets.into_iter().flatten().flatten() {
                    yield_unit().await;
                    if let Some(p) = candidate(t)
                        && segment_inside_island(island, boundaries, end, p).await
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Whether the closed segment `p..q` stays continuously within `island` copper (never crossing
/// exterior air or cutouts). Splits the segment at every boundary intersection and verifies each
/// sub-segment midpoint lies inside or on the island boundary.
async fn segment_inside_island(island: &Regions, boundaries: &[Boundary], p: [f64; 2], q: [f64; 2]) -> bool {
    let d = sub(q, p);
    let seg_len = hypot(d);
    if seg_len <= 1e-6 {
        yield_unit().await;
        return island.signed_point_margin_nm(p).ok().flatten().is_some_and(|m| m <= 1e-3);
    }
    let mut ts = BTreeSet::new();
    let insert = |set: &mut BTreeSet<(u64, u64)>, t: f64| {
        set.insert((f64_order_key(t), t.to_bits()));
    };
    insert(&mut ts, 0.0);
    insert(&mut ts, 1.0);
    let u = [d[0] / seg_len, d[1] / seg_len];
    for boundary in boundaries {
        yield_unit().await;
        for edges in std::iter::once(&boundary.outer).chain(&boundary.holes) {
            yield_unit().await;
            for edge in GeomEdge::from_boundary_loop(edges) {
                yield_unit().await;
                match edge {
                    GeomEdge::Line(a, b) => {
                        let ab = sub(b, a);
                        let ab_len = hypot(ab);
                        let denom = cross(d, ab);
                        if ab_len > 1e-9 && denom.abs() > 1e-12 * seg_len * ab_len {
                            let ap = sub(a, p);
                            let t = cross(ap, ab) / denom;
                            let s = cross(ap, d) / denom;
                            if t > 1e-9 && t < 1.0 - 1e-9 && (-1e-9..=1.0 + 1e-9).contains(&s) {
                                insert(&mut ts, t);
                            }
                        } else {
                            for ep in [a, b] {
                                let rel = sub(ep, p);
                                if cross(u, rel).abs() <= 1e-3 {
                                    let t = dot(rel, u) / seg_len;
                                    if t > 1e-9 && t < 1.0 - 1e-9 {
                                        insert(&mut ts, t);
                                    }
                                }
                            }
                        }
                    }
                    GeomEdge::Arc { center, radius, start_angle, sweep, .. } => {
                        let pc = sub(p, center);
                        let proj = dot(pc, u);
                        let perp_sq = dot(pc, pc) - proj * proj;
                        let disc = radius * radius - perp_sq;
                        if disc >= -1e-6 {
                            let root = disc.max(0.0).sqrt();
                            for dist_along in [-proj - root, -proj + root] {
                                let t = dist_along / seg_len;
                                if t > 1e-9 && t < 1.0 - 1e-9 {
                                    let hit = [p[0] + d[0] * t, p[1] + d[1] * t];
                                    if arc_accepts(sub(hit, center), start_angle, sweep) {
                                        insert(&mut ts, t);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let Some((_, first_bits)) = ts.pop_first() else { return false };
    let mut prev = f64::from_bits(first_bits);
    while let Some((_, bits)) = ts.pop_first() {
        yield_unit().await;
        let next = f64::from_bits(bits);
        if next - prev > 1e-9 {
            let tm = 0.5 * (prev + next);
            let pt = [p[0] + d[0] * tm, p[1] + d[1] * tm];
            yield_unit().await;
            if !island.signed_point_margin_nm(pt).ok().flatten().is_some_and(|m| m <= 1e-3) {
                while ts.pop_first().is_some() {
                    yield_unit().await;
                }
                return false;
            }
        }
        prev = next;
    }
    true
}

/// Shortest positive distance `s > 0` along unit ray `origin + s * dir` to any boundary edge.
async fn ray_first_hit(boundaries: &[Boundary], origin: [f64; 2], dir: [f64; 2]) -> Option<f64> {
    let mut best = f64::INFINITY;
    for boundary in boundaries {
        yield_unit().await;
        for edges in std::iter::once(&boundary.outer).chain(&boundary.holes) {
            yield_unit().await;
            for edge in GeomEdge::from_boundary_loop(edges) {
                yield_unit().await;
                match edge {
                    GeomEdge::Line(a, b) => {
                        let ab = sub(b, a);
                        let ab_len = hypot(ab);
                        let denom = cross(dir, ab);
                        if ab_len > 1e-9 && denom.abs() > 1e-12 * ab_len {
                            let ao = sub(a, origin);
                            let s = cross(ao, ab) / denom;
                            let u_seg = cross(ao, dir) / denom;
                            if s > 1e-6 && (-1e-9..=1.0 + 1e-9).contains(&u_seg) {
                                best = best.min(s);
                            }
                        }
                    }
                    GeomEdge::Arc { center, radius, start_angle, sweep, .. } => {
                        let oc = sub(origin, center);
                        let proj = dot(oc, dir);
                        let perp_sq = dot(oc, oc) - proj * proj;
                        let disc = radius * radius - perp_sq;
                        if disc >= -1e-6 {
                            let root = disc.max(0.0).sqrt();
                            for s in [-proj - root, -proj + root] {
                                if s > 1e-6 {
                                    let hit = [origin[0] + dir[0] * s, origin[1] + dir[1] * s];
                                    if arc_accepts(sub(hit, center), start_angle, sweep) {
                                        best = best.min(s);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    best.is_finite().then_some(best)
}

fn f64_order_key(x: f64) -> u64 {
    let bits = x.to_bits();
    if x.is_sign_negative() { !bits } else { bits ^ (1 << 63) }
}

/// Compare canonical keys without a synchronous walk over a shared prefix of item names.
async fn precedes(v: &Violation, index: usize, other: (Kind, i64, i64, &[String], usize)) -> bool {
    let here = (v.kind, v.at.x_nm, v.at.y_nm);
    let there = (other.0, other.1, other.2);
    if here != there {
        return here < there;
    }
    for (left, right) in v.items.iter().zip(other.3) {
        yield_unit().await;
        if left != right {
            return left < right;
        }
    }
    (v.items.len(), index) <= (other.3.len(), other.4)
}

/// Stream the same JSON bytes as Fingerprint::add. Copper findings have no nets, so items
/// is the last serialized field. Only the retained page gets duplicate keys, at report finish.
async fn publish(found: &mut Findings, mut v: Violation) {
    use sha2::{Digest, Sha256};
    let names = std::mem::take(&mut v.items);
    let empty = serde_json::to_vec(&v).unwrap_or_default();
    let mut hash = Sha256::new();
    debug_assert!(empty.ends_with(b"\"items\":[]}"));
    hash.update(empty.strip_suffix(b"]}").unwrap_or_default());
    v.items = names;
    for (i, name) in v.items.iter().enumerate() {
        yield_unit().await;
        #[cfg(test)]
        HASHED_NAMES.update(|n| n + 1);
        if i != 0 {
            hash.update(b",");
        }
        hash.update(serde_json::to_vec(name).unwrap_or_default());
    }
    hash.update(b"]}");
    found.fingerprint.add_digest(&hash.finalize());
    let index = found.total;
    found.total += 1;
    *found.counts.entry(v.kind).or_default() += 1;
    if let Some(super::Cursor((kind, x, y, items, order))) = &found.page.after
        && precedes(&v, index, (*kind, *x, *y, items, *order)).await
    {
        found.before += 1;
    } else {
        let (mut lo, mut hi) = (0, found.copper.len());
        while lo < hi {
            yield_unit().await;
            let mid = (lo + hi) / 2;
            let (order, other) = &found.copper[mid];
            if precedes(&v, index, (other.kind, other.at.x_nm, other.at.y_nm, &other.items, *order)).await {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        found.copper.insert(lo, (index, v));
        if found.copper.len() + found.listed.len() <= found.page.retained() {
            return;
        }
        // No other check produces either copper kind, so kind alone orders the two tails.
        if let (Some((key, _)), Some((_, tail))) = (found.listed.last_key_value(), found.copper.last())
            && key.0 > tail.kind
        {
            if let Some((mut key, mut removed)) = found.listed.pop_last() {
                while key.3.pop().is_some() {
                    yield_unit().await;
                }
                while let Some(mut net) = removed.nets.pop() {
                    yield_unit().await;
                    while net.terminals.pop().is_some() {
                        yield_unit().await;
                    }
                }
                v = removed;
            } else {
                return;
            }
        } else if let Some((_, removed)) = found.copper.pop() {
            v = removed;
        } else {
            return;
        }
    }
    while v.items.pop().is_some() {
        yield_unit().await;
    }
}

#[cfg(test)]
thread_local! {
    static HASHED_NAMES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn publishing_many_items_streams_names_and_preserves_pages() {
    let mut page = super::Page { limit: 1, ..Default::default() };
    for _ in 0..2 {
        let mut expected = Findings::new(page.clone());
        let mut actual = Findings::new(page.clone());
        for kind in [Kind::CopperSliver, Kind::ConnectionWidth, Kind::ConnectionWidth] {
            let v = Violation {
                kind,
                at: Point { x_nm: 0, y_nm: 1 },
                items: (0..257).map(|i| format!("pad-\"{i:03}\"")).collect(),
                message: "narrow".into(),
                nets: Vec::new(),
            };
            expected.push(v.clone());
            let mut task = std::pin::pin!(publish(&mut actual, v));
            let mut cx = Context::from_waker(Waker::noop());
            HASHED_NAMES.set(0);
            loop {
                let before = HASHED_NAMES.get();
                let result = task.as_mut().poll(&mut cx);
                assert!(HASHED_NAMES.get() - before <= 1);
                if result.is_ready() {
                    break;
                }
            }
            assert_eq!(HASHED_NAMES.get(), 257);
        }
        actual.merge_copper();
        assert_eq!(actual.listed, expected.listed);
        assert_eq!(actual.fingerprint, expected.fingerprint);
        assert_eq!(actual.before, expected.before);
        assert_eq!(actual.counts, expected.counts);
        page.after = Some(super::Cursor(expected.listed.first_key_value().unwrap().0.clone()));
    }
}

#[test]
fn net_tie_walk_reuses_the_accepted_projection() {
    use crate::board::{pad_groups::Group, track::tests::routed_fixture, update::TERMINAL_NET_INDEX_BUILDS};
    let session = routed_fixture();
    let mut project = session.project().unwrap().clone();
    let target = project.board_target().unwrap();
    let board = Arc::make_mut(&mut project.board);
    let key = board.footprints()[0].key().unwrap();
    let definition = Arc::make_mut(board.definitions.get_mut(&key).unwrap());
    definition.net_ties = vec![Group { id: "bridge".into(), pads: vec!["1".into(), "2".into()] }];
    let view = project.board_view(target).unwrap();
    let mut projection = Default::default();
    TERMINAL_NET_INDEX_BUILDS.set(0);
    assert!(view.footprints_batch(&mut projection, 0, 1).next().is_some());
    assert_eq!(TERMINAL_NET_INDEX_BUILDS.get(), 1);
    let mut task = std::pin::pin!(collect_net_ties(view, projection.clone()));
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        let result = task.as_mut().poll(&mut cx);
        assert_eq!(TERMINAL_NET_INDEX_BUILDS.get(), 1);
        if result.is_ready() {
            break;
        }
    }
}

/// Collect authored footprint net-tie copper paths once per check when any definition has ties.
async fn collect_net_ties(view: BoardView<'_>, mut projection: crate::board::view::ProjectionIndex) -> Vec<NetTieArtwork> {
    let board = &view.project().board;
    let mut has_ties = false;
    for definition in board.definitions.values() {
        yield_unit().await;
        if !definition.net_ties.is_empty() {
            has_ties = true;
            break;
        }
    }
    if !has_ties {
        return Vec::new();
    }
    let mut ties = Vec::new();
    // Reuse the job's accepted terminal index instead of rebuilding it before the first yield.
    for footprint in view.footprints_batch(&mut projection, 0, board.footprints.len()) {
        yield_unit().await;
        for graphic in footprint.user_graphics {
            yield_unit().await;
            if !matches!(graphic.copper_owner, Some(CopperOwner::NetTie { .. })) || graphic.points.len() < 3 {
                continue;
            }
            let mut points = Vec::new();
            for p in &graphic.points {
                yield_unit().await;
                points.push([p.x_nm, p.y_nm]);
            }
            let Some(bounds) = points_bounds(&points).await else { continue };
            ties.push(NetTieArtwork { layer: graphic.layer, owner: footprint.id.clone(), points, bounds });
        }
    }
    ties
}

async fn points_bounds(points: &[[i64; 2]]) -> Option<[f64; 4]> {
    let &[first_x, first_y] = points.first()?;
    let mut bounds = [first_x as f64, first_y as f64, first_x as f64, first_y as f64];
    for &[x, y] in &points[1..] {
        yield_unit().await;
        bounds[0] = bounds[0].min(x as f64);
        bounds[1] = bounds[1].min(y as f64);
        bounds[2] = bounds[2].max(x as f64);
        bounds[3] = bounds[3].max(y as f64);
    }
    Some(bounds)
}

/// Whether two spatially overlapping pieces on one copper layer can physically touch.
async fn pieces_may_connect(a: &Piece, b: &Piece, fill: Option<&Fill>) -> bool {
    match (&a.source, &b.source) {
        (PieceSource::Item(_), PieceSource::Item(_)) => a.item_island == b.item_island,
        (PieceSource::Item(item_idx), PieceSource::ZoneIsland { zone_idx, island_idx, .. })
        | (PieceSource::ZoneIsland { zone_idx, island_idx, .. }, PieceSource::Item(item_idx)) => {
            let Some(island) = fill.and_then(|f| f.zones.get(*zone_idx)).and_then(|z| z.islands.get(*island_idx)) else { return false };
            for contact in &island.contacts {
                yield_unit().await;
                if contact == item_idx {
                    return true;
                }
            }
            false
        }
        // Overlapping zones on the same layer or net-tie artwork are grouped; `Regions::islands()`
        // separates any non-touching parts cleanly.
        _ => true,
    }
}

async fn uf_find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        yield_unit().await;
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// Exact minimum width for simple convex single-item primitives (circles, vias, obrounds,
/// straight tracks, non-self-overlapping arcs, rectangles). Returns `None` for shaped/compound
/// lands so they always go through the exact planar inspector.
fn simple_convex_min_width(contour: &Contour) -> Option<f64> {
    if contour.resolved_regions().is_some() {
        return None;
    }
    if let Some(arc) = contour.arc_geometry() {
        return (arc.radius() > arc.half_width()).then_some(2.0 * arc.half_width());
    }
    let (core, radius) = contour.rounded_core()?;
    match core.len() {
        1 | 2 => Some(2.0 * radius),
        4 => {
            let edge = |a: Point, b: Point| ((b.x_nm - a.x_nm) as f64, (b.y_nm - a.y_nm) as f64);
            let e0 = edge(core[0], core[1]);
            let e1 = edge(core[1], core[2]);
            let e2 = edge(core[2], core[3]);
            let e3 = edge(core[3], core[0]);
            let l0 = e0.0.hypot(e0.1);
            let l1 = e1.0.hypot(e1.1);
            let l2 = e2.0.hypot(e2.1);
            let l3 = e3.0.hypot(e3.1);
            let scale = l0.max(l1).max(1.0);
            let rect = (l0 - l2).abs() <= 1e-3 * scale && (l1 - l3).abs() <= 1e-3 * scale && (e0.0 * e1.0 + e0.1 * e1.1).abs() <= 1e-3 * l0 * l1;
            rect.then_some(l0.min(l1) + 2.0 * radius)
        }
        _ => None,
    }
}

/// Convert one cluster piece to planar `Regions`.
async fn convert_piece(piece: &Piece, geometry: &BoardGeometry, fill: Option<&Fill>, ties: &[NetTieArtwork]) -> Option<MemberRegion> {
    match &piece.source {
        PieceSource::Item(idx) => {
            let item = geometry.items.get(*idx)?;
            let region = contour_to_region(&item.contour)?;
            yield_unit().await;
            let bounds = region.bounds_nm().unwrap_or(piece.bounds);
            let pad_or_via_anchor = matches!(item.kind, ObjectKind::Pad | ObjectKind::Via).then_some([item.at.x_nm as f64, item.at.y_nm as f64]);
            Some(MemberRegion { name: item.name.clone(), region, bounds, pad_or_via_anchor })
        }
        PieceSource::NetTie(idx) => {
            let NetTieArtwork { owner, points, .. } = &ties[*idx];
            let region = Regions::polygon(points).ok()?;
            if region.is_empty() {
                return None;
            }
            yield_unit().await;
            let bounds = region.bounds_nm().unwrap_or(piece.bounds);
            Some(MemberRegion { name: owner.clone(), region, bounds, pad_or_via_anchor: None })
        }
        PieceSource::ZoneIsland { zone_id, zone_idx, island_idx } => {
            let island = fill?.zones.get(*zone_idx)?.islands.get(*island_idx)?;
            if island.region.is_empty() {
                return None;
            }
            let bounds = piece.bounds;
            Some(MemberRegion { name: zone_id.to_string(), region: island.region.clone(), bounds, pad_or_via_anchor: None })
        }
    }
}

/// Convert a physical contour to exact planar `Regions` without extra approximation.
fn contour_to_region(contour: &Contour) -> Option<Regions> {
    if let Some(material) = contour.resolved_regions() {
        return (!material.is_empty()).then(|| material.clone());
    }
    if let Some(arc) = contour.arc_geometry() {
        let region = arc.stroke_regions(0.0).ok()?;
        return (!region.is_empty()).then_some(region);
    }
    let region = contour.planar_region(|p| [p.x_nm, p.y_nm], 0).ok()?;
    (!region.is_empty()).then_some(region)
}

/// Generate candidates conservatively: even a one-nanometre shortfall must lose its core.
/// Equality can disappear too; only the measured width decides whether to report it.
fn opening_radius(limit_nm: i64) -> i64 {
    limit_nm / 2 + 1
}

/// Morphologically open `island` at `radius` and compute its difference `island \ opened`.
async fn open_and_diff(island: &Regions, radius: i64, retries: i64) -> Option<OpenedIsland> {
    if radius <= 0 {
        return None;
    }
    let mut opened = None;
    for attempt in 0..=retries {
        let r = radius - attempt * OPENING_RETRY_STEP_NM;
        if r <= 0 {
            break;
        }
        yield_unit().await;
        let Ok(core) = island.offset_line_arc(-r) else { continue };
        if core.is_empty() {
            opened = Some(core);
            break;
        }
        yield_unit().await;
        let Ok(grown) = core.offset_line_arc(r) else { continue };
        yield_unit().await;
        let Ok(clipped) = grown.boolean(island, Operation::Intersection) else { continue };
        opened = Some(clipped);
        break;
    }
    let opened = opened?;
    if opened.is_empty() {
        return Some(OpenedIsland { opened, opened_islands: Vec::new(), diff: Vec::new() });
    }
    yield_unit().await;
    let diff_region = island.boolean(&opened, Operation::Difference).ok()?;
    let mut opened_islands = Vec::new();
    yield_unit().await;
    for part in opened.islands() {
        opened_islands.push(part);
        yield_unit().await;
    }
    let mut diff = Vec::new();
    yield_unit().await;
    for component in diff_region.islands() {
        diff.push(DiffCandidate { component });
        yield_unit().await;
    }
    Some(OpenedIsland { opened, opened_islands, diff })
}

/// Directed boundary segment in nanometres (line or circular arc).
#[derive(Clone, Copy)]
enum GeomEdge {
    Line([f64; 2], [f64; 2]),
    Arc { center: [f64; 2], radius: f64, start_angle: f64, sweep: f64, start: [f64; 2], end: [f64; 2] },
}

impl GeomEdge {
    fn from_boundary_loop(edges: &[Edge]) -> impl Iterator<Item = Self> + '_ {
        let n = edges.len();

        let start_of = |e: Edge| match e {
            Edge::Line { start_nm } | Edge::Arc { start_nm, .. } => start_nm,
        };
        edges.iter().enumerate().map(move |(i, &edge)| {
            let end = start_of(edges[(i + 1) % n]);
            match edge {
                Edge::Line { start_nm } => Self::Line(start_nm, end),
                Edge::Arc { start_nm, center_nm, radius_nm, sweep_rad } => {
                    let start_angle = (start_nm[1] - center_nm[1]).atan2(start_nm[0] - center_nm[0]);
                    Self::Arc { center: center_nm, radius: radius_nm, start_angle, sweep: sweep_rad, start: start_nm, end }
                }
            }
        })
    }

    fn start(self) -> [f64; 2] {
        match self {
            Self::Line(a, _) => a,
            Self::Arc { start, .. } => start,
        }
    }

    fn end(self) -> [f64; 2] {
        match self {
            Self::Line(_, b) => b,
            Self::Arc { end, .. } => end,
        }
    }

    fn length(self) -> f64 {
        match self {
            Self::Line(a, b) => dist(a, b),
            Self::Arc { radius, sweep, .. } => radius * sweep.abs(),
        }
    }

    fn sample(self, t: f64) -> [f64; 2] {
        match self {
            Self::Line(a, b) => [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t],
            Self::Arc { center, radius, start_angle, sweep, .. } => {
                let angle = start_angle + sweep * t;
                [center[0] + radius * angle.cos(), center[1] + radius * angle.sin()]
            }
        }
    }
}

/// Tag classifying each edge of `∂C` as either lying on `∂O` (contact with opened island `k`)
/// or lying on the free copper boundary `∂R \ ∂O`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeTag {
    Contact(usize),
    Free,
}

async fn classify_edge(edge: GeomEdge, opened: &Regions, opened_islands: &[Regions]) -> EdgeTag {
    let samples = [edge.sample(0.25), edge.sample(0.5), edge.sample(0.75)];
    for pt in samples {
        yield_unit().await;
        if !opened.signed_point_margin_nm(pt).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM) {
            return EdgeTag::Free;
        }
    }
    if opened_islands.len() <= 1 {
        return EdgeTag::Contact(0);
    }
    let mid = samples[1];
    let mut best_idx = 0;
    let mut best_margin = f64::INFINITY;
    for (idx, island) in opened_islands.iter().enumerate() {
        yield_unit().await;
        if let Ok(Some(margin)) = island.signed_point_margin_nm(mid)
            && margin < best_margin
        {
            best_margin = margin;
            best_idx = idx;
        }
    }
    EdgeTag::Contact(best_idx)
}

/// Partition the outer loop of `C` into alternating contact runs (`K`) and free copper walls (`F`).
/// When two distinct contact runs (on different islands of `O`) meet at a single shared vertex,
/// that vertex is preserved as a zero-length free wall so zero-length pinches are measured too.
struct BoundaryPartition {
    contact_runs: usize,
    contact_endpoints: Vec<[f64; 2]>,
    free_walls: Vec<Vec<GeomEdge>>,
}

async fn partition_boundary(boundary: &Boundary, opened: &Regions, opened_islands: &[Regions]) -> BoundaryPartition {
    let mut tagged = Vec::new();
    let mut change = None;
    for e in GeomEdge::from_boundary_loop(&boundary.outer) {
        yield_unit().await;
        if e.length() <= 1e-3 {
            continue;
        }
        let tag = classify_edge(e, opened, opened_islands).await;
        if change.is_none() && tagged.last().is_some_and(|&(prev, _)| prev != tag) {
            change = Some(tagged.len());
        }
        tagged.push((tag, e));
    }
    let start = change.unwrap_or(0);
    let mut runs: Vec<(EdgeTag, Vec<GeomEdge>)> = Vec::new();
    for &(tag, edge) in tagged[start..].iter().chain(&tagged[..start]) {
        yield_unit().await;
        if let Some((last_tag, last_edges)) = runs.last_mut()
            && *last_tag == tag
        {
            last_edges.push(edge);
        } else {
            runs.push((tag, vec![edge]));
        }
    }
    let mut contact_runs = 0;
    let mut contact_endpoints = Vec::new();
    let mut free_walls = Vec::new();
    for i in 0..runs.len() {
        yield_unit().await;
        let (tag, ref run_edges) = runs[i];
        match tag {
            EdgeTag::Contact(_) => {
                contact_runs += 1;
                if let (Some(first), Some(last)) = (run_edges.first(), run_edges.last()) {
                    contact_endpoints.push(first.start());
                    contact_endpoints.push(last.end());
                }
                // Check if the next run is a DIFFERENT contact island with no free edge between.
                let next_idx = (i + 1) % runs.len();
                if next_idx != i
                    && matches!(runs[next_idx].0, EdgeTag::Contact(_))
                    && runs[next_idx].0 != tag
                    && let Some(last) = run_edges.last()
                {
                    let v = last.end();
                    free_walls.push(vec![GeomEdge::Line(v, v)]);
                }
            }
            EdgeTag::Free => {
                free_walls.push(std::mem::take(&mut runs[i].1));
            }
        }
    }
    // Any hole inside `C` contributes its free edges as an additional wall.
    for hole in &boundary.holes {
        yield_unit().await;
        let mut hole_edges = Vec::new();
        for e in GeomEdge::from_boundary_loop(hole) {
            yield_unit().await;
            if e.length() > 1e-3 && matches!(classify_edge(e, opened, opened_islands).await, EdgeTag::Free) {
                hole_edges.push(e);
            }
        }
        if !hole_edges.is_empty() {
            free_walls.push(hole_edges);
        }
    }
    while runs.pop().is_some() {
        yield_unit().await;
    }
    BoundaryPartition { contact_runs, contact_endpoints, free_walls }
}

async fn release_boundaries(mut boundaries: Vec<Boundary>) {
    while let Some(mut boundary) = boundaries.pop() {
        yield_unit().await;
        while boundary.holes.pop().is_some() {
            yield_unit().await;
        }
    }
}

async fn partition_candidate(candidate: &Regions, opened: &Regions, opened_islands: &[Regions]) -> Option<BoundaryPartition> {
    yield_unit().await;
    let boundaries = candidate.boundaries().ok()?;
    let part = partition_boundary(boundaries.first()?, opened, opened_islands).await;
    release_boundaries(boundaries).await;
    Some(part)
}

/// Measure a candidate component `C ⊂ R \ O` as a connection-width neck.
/// Returns `Some((measured_width_nm, narrowest_point))` when `C` is a neck strictly narrower
/// than `limit_nm`.
async fn measure_neck(
    parent: &Regions,
    opened: &Regions,
    opened_islands: &[Regions],
    candidate: &Regions,
    members: &[MemberRegion],
    limit_nm: i64,
) -> Option<(f64, Point)> {
    let mut part = partition_candidate(candidate, opened, opened_islands).await?;
    let result = neck_width(&part, parent, opened, candidate, members, limit_nm).await;
    while part.free_walls.pop().is_some() {
        yield_unit().await;
    }
    result
}

async fn neck_width(
    part: &BoundaryPartition,
    parent: &Regions,
    opened: &Regions,
    candidate: &Regions,
    members: &[MemberRegion],
    limit_nm: i64,
) -> Option<(f64, Point)> {
    // Case 1: Classic neck / bridge (touches `O` along >= 2 separate contact runs -> >= 2 free walls).
    if part.contact_runs >= 2 && part.free_walls.len() >= 2 {
        let mut best: Option<(f64, [f64; 2])> = None;
        for i in 0..part.free_walls.len() {
            yield_unit().await;
            for j in (i + 1)..part.free_walls.len() {
                yield_unit().await;
                if let Some((d, mid)) = wall_pair_closest(&part.free_walls[i], &part.free_walls[j], parent).await
                    && best.is_none_or(|(best_d, _)| d < best_d)
                {
                    best = Some((d, mid));
                }
            }
        }
        let (width_nm, mid) = best?;
        if width_nm + WIDTH_TOL_NM < limit_nm as f64 {
            return Some((width_nm, point_round(mid)));
        }
        return None;
    }

    // Case 2: A narrow pad or via (whose own body is narrower than `limit_nm`, so it vanished
    // from `O`) connected to a wider copper body `O` through `candidate`.
    if part.contact_runs == 1 && part.contact_endpoints.len() == 2 && contains_detached_pad_or_via(candidate, opened, members).await {
        let entry_a = part.contact_endpoints[0];
        let entry_b = part.contact_endpoints[1];
        let entry_width = dist(entry_a, entry_b);
        let entry_mid = [(entry_a[0] + entry_b[0]) * 0.5, (entry_a[1] + entry_b[1]) * 0.5];
        // Also check the narrowest cross-section along the free wall if the neck pinches further
        // before reaching the pad/via.
        let mut best_w = entry_width;
        let mut best_pt = entry_mid;
        if let Some(wall) = part.free_walls.first()
            && let Some((pinch_w, pinch_pt)) = narrowest_peninsula_throat(wall, entry_a, entry_b, parent).await
            && pinch_w < best_w
        {
            best_w = pinch_w;
            best_pt = pinch_pt;
        }
        if best_w + WIDTH_TOL_NM < limit_nm as f64 {
            return Some((best_w, point_round(best_pt)));
        }
    }
    None
}

/// Whether `candidate` contains the anchor of a pad or via that does not itself survive in `O`.
async fn contains_detached_pad_or_via(candidate: &Regions, opened: &Regions, members: &[MemberRegion]) -> bool {
    yield_unit().await;
    let Some(c_bounds) = candidate.bounds_nm() else { return false };
    for member in members {
        yield_unit().await;
        let Some(anchor) = member.pad_or_via_anchor else { continue };
        if !point_in_bounds(anchor, c_bounds, 100.0) {
            continue;
        }
        let in_candidate = candidate.signed_point_margin_nm(anchor).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
        if !in_candidate {
            continue;
        }
        yield_unit().await;
        let in_opened = opened.signed_point_margin_nm(anchor).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
        if !in_opened {
            return true;
        }
    }
    false
}

/// For a single-contact peninsula containing a detached pad/via, find any throat narrower than
/// the contact chord by splitting the free wall at its point farthest from the contact.
async fn narrowest_peninsula_throat(wall: &[GeomEdge], entry_a: [f64; 2], entry_b: [f64; 2], parent: &Regions) -> Option<(f64, [f64; 2])> {
    if wall.len() < 3 {
        return None;
    }
    let entry_mid = [(entry_a[0] + entry_b[0]) * 0.5, (entry_a[1] + entry_b[1]) * 0.5];
    let mut far_idx = 0;
    let mut far_dist = 0.;
    for (i, e) in wall.iter().enumerate() {
        yield_unit().await;
        let d = dist(e.sample(0.5), entry_mid);
        if d >= far_dist {
            far_idx = i;
            far_dist = d;
        }
    }
    if far_idx == 0 || far_idx + 1 >= wall.len() {
        return None;
    }
    // Exclude the edge at `far_idx` itself so adjacent edges meeting at the far end don't read 0.
    let left = &wall[..far_idx];
    let right = &wall[far_idx + 1..];
    wall_pair_closest(left, right, parent).await
}

/// Whether a single-contact component `C ⊂ R \ O` is a protruding copper sliver/wedge rather
/// than a normal corner cap (90°, 135°, 45° corners protrude at most `1.613 * r < 2 * r = limit`).
async fn is_protruding_sliver(opened: &Regions, opened_islands: &[Regions], candidate: &Regions, members: &[MemberRegion], limit_nm: i64) -> bool {
    let Some(mut part) = partition_candidate(candidate, opened, opened_islands).await else {
        return false;
    };
    if part.contact_runs != 1 || contains_detached_pad_or_via(candidate, opened, members).await {
        while part.free_walls.pop().is_some() {
            yield_unit().await;
        }
        return false;
    }
    let mut max_protrusion = 0.0_f64;
    for wall in part.free_walls {
        yield_unit().await;
        for edge in wall {
            yield_unit().await;
            for pt in [edge.start(), edge.sample(0.5), edge.end()] {
                yield_unit().await;
                if let Ok(Some(margin)) = opened.signed_point_margin_nm(pt) {
                    max_protrusion = max_protrusion.max(margin);
                }
            }
        }
    }
    max_protrusion > limit_nm as f64
}

/// An eroded core can collapse to a point or split before the final integer offset.
/// Check the whole island, not just the component containing the initial sample.
/// Signed clearance is 1-Lipschitz, so the center clearance plus the half-diagonal
/// bounds every possible disk radius in a cell. Split depth-first on the longer axis.
async fn isolated_below_limit(island: &Regions, limit_nm: i64) -> Option<bool> {
    let required = (limit_nm as f64 - WIDTH_TOL_NM) * 0.5;
    yield_unit().await;
    let [x0, y0, x1, y1] = island.bounds_nm()?;
    // A qualifying disk must fit entirely inside the island's bounding box.
    let mut cells = vec![[x0 + required, y0 + required, x1 - required, y1 - required]];
    while let Some([left, bottom, right, top]) = cells.pop() {
        yield_unit().await;
        if left > right || bottom > top {
            continue;
        }
        let center = [(left + right) * 0.5, (bottom + top) * 0.5];
        let radius = -island.signed_point_margin_nm(center).ok().flatten()?;
        let dx = right - left;
        let dy = top - bottom;
        let reach = dx.hypot(dy) * 0.5;
        if radius + reach < required {
            continue;
        }
        // Do not report an unresolved tangency. Stop also at floating-point resolution.
        if radius >= required || reach <= 0.001 {
            return Some(false);
        }
        let [x, y] = center;
        if dx >= dy && left < x && x < right {
            cells.push([x, bottom, right, top]);
            cells.push([left, bottom, x, top]);
        } else if bottom < y && y < top {
            cells.push([left, y, right, top]);
            cells.push([left, bottom, right, y]);
        } else {
            return Some(false);
        }
    }
    Some(true)
}

/// Search for a medial core, suspending before each kernel invocation.
async fn measure_sliver(parent: &Regions, target: &Regions, opened: Option<&Regions>, limit_nm: i64) -> Option<(f64, Point)> {
    let mut lo = 0;
    let mut hi = opening_radius(limit_nm);
    let mut best_core = None;
    for _ in 0..SLIVER_SEARCH_STEPS {
        if lo + 1 >= hi {
            break;
        }
        yield_unit().await;
        let mid = lo + (hi - lo) / 2;
        match target.offset_line_arc(-mid) {
            Ok(core) if !core.is_empty() => {
                lo = mid;
                best_core = Some(core);
            }
            _ => hi = mid,
        }
    }
    let pt = match interior_point(best_core.as_ref().unwrap_or(target)).await {
        Some(p) => p,
        None => interior_point(target).await?,
    };
    yield_unit().await;
    // Measure exact distance to the full parent copper boundary `∂R`.
    let margin = parent.signed_point_margin_nm(pt).ok().flatten()?;
    let width_nm = (-margin * 2.0).max(0.0);
    if width_nm + WIDTH_TOL_NM >= limit_nm as f64 {
        return None;
    }
    if opened.is_none() && !isolated_below_limit(parent, limit_nm).await? {
        return None;
    }
    // Ensure protruding slivers report a point strictly inside `target` (outside `opened`).
    yield_unit().await;
    if let Some(opened) = opened
        && opened.signed_point_margin_nm(pt).ok().flatten().is_some_and(|m| m < -CONTACT_TOL_NM)
    {
        return None;
    }
    Some((width_nm, point_round(pt)))
}

/// Return a point strictly inside `region` (exact center when inside, otherwise horizontal
/// scanline midpoint over the widest interior chord).
async fn interior_point(region: &Regions) -> Option<[f64; 2]> {
    yield_unit().await;
    let [min_x, min_y, max_x, max_y] = region.bounds_nm()?;
    let center = [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5];
    yield_unit().await;
    if region.signed_point_margin_nm(center).ok().flatten().is_some_and(|m| m < 0.0) {
        return Some(center);
    }
    yield_unit().await;
    let boundaries = region.boundaries().ok()?;
    for fraction in [0.5, 0.25, 0.75, 0.375, 0.625, 0.125, 0.875] {
        let y = min_y + (max_y - min_y) * fraction;
        // Include a serial so coincident crossings retain their multiplicity.
        let mut xs = BTreeSet::new();
        let mut crossings = Vec::with_capacity(2);
        for b in &boundaries {
            yield_unit().await;
            for lp in std::iter::once(&b.outer).chain(&b.holes) {
                yield_unit().await;
                for edge in GeomEdge::from_boundary_loop(lp) {
                    yield_unit().await;
                    horizontal_crossings(edge, y, &mut crossings);
                    for x in crossings.drain(..) {
                        xs.insert((f64_order_key(x), xs.len(), x.to_bits()));
                    }
                }
            }
        }
        let mut best: Option<(f64, [f64; 2])> = None;
        while let (Some((_, _, a)), Some((_, _, b))) = (xs.pop_first(), xs.pop_first()) {
            yield_unit().await;
            let pair = [f64::from_bits(a), f64::from_bits(b)];
            let span = pair[1] - pair[0];
            if span <= 0.0 {
                continue;
            }
            let cand = [(pair[0] + pair[1]) * 0.5, y];
            if region.signed_point_margin_nm(cand).ok().flatten().is_some_and(|m| m < 0.0) && best.is_none_or(|(best_span, _)| span > best_span) {
                best = Some((span, cand));
            }
        }
        if let Some((_, pt)) = best {
            release_boundaries(boundaries).await;
            return Some(pt);
        }
    }
    release_boundaries(boundaries).await;
    // Fallback for sub-nanometre eroded cores: return the center of the core's bounds.
    Some(center)
}

/// Exact horizontal scanline `y` crossings of a line or circular arc, using half-open Y intervals
/// so vertices are counted once.
fn horizontal_crossings(edge: GeomEdge, y: f64, out: &mut Vec<f64>) {
    match edge {
        GeomEdge::Line(a, b) => {
            if (a[1] <= y && b[1] > y) || (b[1] <= y && a[1] > y) {
                let t = (y - a[1]) / (b[1] - a[1]);
                out.push(a[0] + (b[0] - a[0]) * t);
            }
        }
        GeomEdge::Arc { center, radius, start_angle, sweep, .. } => {
            let dy = y - center[1];
            if dy.abs() >= radius {
                return;
            }
            let dx = (radius * radius - dy * dy).sqrt();
            // Check both circle intersections; skip horizontal tangencies (dy == ±radius already excluded).
            for sx in [-dx, dx] {
                let angle = dy.atan2(sx);
                let delta = ((angle - start_angle) * sweep.signum()).rem_euclid(TAU);
                if delta > 1e-12 && delta < sweep.abs() - 1e-12 {
                    out.push(center[0] + sx);
                } else if delta <= 1e-12 || (delta - sweep.abs()).abs() <= 1e-12 {
                    // Half-open endpoint rule: include only if the arc goes strictly above `y` locally.
                    let near = if delta <= 1e-12 { start_angle + sweep.signum() * 1e-6 } else { start_angle + sweep - sweep.signum() * 1e-6 };
                    if center[1] + radius * near.sin() > y {
                        out.push(center[0] + sx);
                    }
                }
            }
        }
    }
}

/// Closest pair across two free copper walls, returning `(distance_nm, midpoint_nm)`.
/// Candidate pairs whose midpoint falls strictly outside the parent copper `parent` are skipped.
async fn wall_pair_closest(a: &[GeomEdge], b: &[GeomEdge], parent: &Regions) -> Option<(f64, [f64; 2])> {
    let mut best: Option<(f64, [f64; 2])> = None;
    let mut best_inset = 0.0;
    for &e1 in a {
        yield_unit().await;
        for &e2 in b {
            yield_unit().await;
            let (d, p1, p2) = edge_pair_closest(e1, e2);
            // A shoulder endpoint can tie the full parallel span. Prefer the pair
            // farthest from edge ends, ignoring only floating-point roundoff.
            let inset = dist(p1, e1.start()).min(dist(p1, e1.end())).min(dist(p2, e2.start())).min(dist(p2, e2.end()));
            if best.is_some_and(|(best_d, _)| d > best_d + 1e-6 || ((d - best_d).abs() <= 1e-6 && inset <= best_inset)) {
                continue;
            }
            let mid = [(p1[0] + p2[0]) * 0.5, (p1[1] + p2[1]) * 0.5];
            yield_unit().await;
            let inside = parent.signed_point_margin_nm(mid).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
            if inside {
                best_inset = inset;
                best = Some((d, mid));
            }
        }
    }
    best
}

/// Exact closest pair `(distance_nm, p1, p2)` between two boundary edges (Line or Arc).
/// Parallel overlapping lines and concentric overlapping arcs return the midpoint of their
/// overlap so findings mark the center of a uniform neck rather than one end.
fn edge_pair_closest(e1: GeomEdge, e2: GeomEdge) -> (f64, [f64; 2], [f64; 2]) {
    match (e1, e2) {
        (GeomEdge::Line(a, b), GeomEdge::Line(c, d)) => line_line_closest(a, b, c, d),
        (GeomEdge::Line(a, b), GeomEdge::Arc { center, radius, start_angle, sweep, start, end }) => {
            line_arc_closest(a, b, center, radius, start_angle, sweep, start, end)
        }
        (GeomEdge::Arc { center, radius, start_angle, sweep, start, end }, GeomEdge::Line(a, b)) => {
            let (dist_nm, p_line, p_arc) = line_arc_closest(a, b, center, radius, start_angle, sweep, start, end);
            (dist_nm, p_arc, p_line)
        }
        (
            GeomEdge::Arc { center: c1, radius: r1, start_angle: s1, sweep: w1, start: a1, end: b1 },
            GeomEdge::Arc { center: c2, radius: r2, start_angle: s2, sweep: w2, start: a2, end: b2 },
        ) => arc_arc_closest((c1, r1, s1, w1, a1, b1), (c2, r2, s2, w2, a2, b2)),
    }
}

fn line_line_closest(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> (f64, [f64; 2], [f64; 2]) {
    if let Some(hit) = segments_intersect(a, b, c, d) {
        return (0.0, hit, hit);
    }
    let ab = sub(b, a);
    let cd = sub(d, c);
    let len_ab = hypot(ab);
    let len_cd = hypot(cd);
    // Parallel overlapping segments: choose the midpoint of their projected overlap.
    if len_ab > 1e-9 && len_cd > 1e-9 && cross(ab, cd).abs() <= 1e-6 * len_ab.min(len_cd) {
        let u = [ab[0] / len_ab, ab[1] / len_ab];
        let tc = dot(sub(c, a), u);
        let td = dot(sub(d, a), u);
        let lo = tc.min(td).max(0.0);
        let hi = tc.max(td).min(len_ab);
        if hi >= lo {
            let t_mid = 0.5 * (lo + hi);
            let p1 = [a[0] + u[0] * t_mid, a[1] + u[1] * t_mid];
            let p2 = point_to_segment(p1, c, d);
            return (dist(p1, p2), p1, p2);
        }
    }
    let candidates = [(a, point_to_segment(a, c, d)), (b, point_to_segment(b, c, d)), (point_to_segment(c, a, b), c), (point_to_segment(d, a, b), d)];
    let mut best = (dist(candidates[0].0, candidates[0].1), candidates[0].0, candidates[0].1);
    for (p1, p2) in candidates.into_iter().skip(1) {
        let d = dist(p1, p2);
        if d < best.0 {
            best = (d, p1, p2);
        }
    }
    best
}

#[test]
fn tapered_walls_use_the_narrow_end_in_either_direction() {
    let (a, b) = ([0., 0.], [6_000_000., 0.]);
    let (c, d) = ([0., 79_999.], [6_000_000., 80_001.]);
    for (start, end) in [(a, b), (b, a)] {
        for (other_start, other_end) in [(c, d), (d, c)] {
            let (width, first, second) = line_line_closest(start, end, other_start, other_end);
            assert_eq!((width, first, second), (79_999., a, c));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn line_arc_closest(
    a: [f64; 2],
    b: [f64; 2],
    center: [f64; 2],
    radius: f64,
    start_angle: f64,
    sweep: f64,
    arc_start: [f64; 2],
    arc_end: [f64; 2],
) -> (f64, [f64; 2], [f64; 2]) {
    // Check exact segment-arc intersections first.
    let ab = sub(b, a);
    let len = hypot(ab);
    if len > 1e-9 {
        let u = [ab[0] / len, ab[1] / len];
        let ac = sub(a, center);
        let proj = dot(ac, u);
        let perp_sq = dot(ac, ac) - proj * proj;
        let disc = radius * radius - perp_sq;
        if disc >= 0.0 {
            let root = disc.sqrt();
            for t in [-proj - root, -proj + root] {
                if t >= -1e-6 && t <= len + 1e-6 {
                    let t_clamped = t.clamp(0.0, len);
                    let pt = [a[0] + u[0] * t_clamped, a[1] + u[1] * t_clamped];
                    if arc_accepts(sub(pt, center), start_angle, sweep) {
                        return (0.0, pt, pt);
                    }
                }
            }
        }
    }
    let mut best = (f64::INFINITY, a, arc_start);
    let mut consider = |p1: [f64; 2], p2: [f64; 2]| {
        let d = dist(p1, p2);
        if d < best.0 {
            best = (d, p1, p2);
        }
    };
    // Closest point on the line to the arc's center projects radially onto the arc.
    let q = point_to_segment(center, a, b);
    let radial = sub(q, center);
    let r_len = hypot(radial);
    if r_len > 1e-9 {
        if arc_accepts(radial, start_angle, sweep) {
            consider(q, [center[0] + radial[0] * (radius / r_len), center[1] + radial[1] * (radius / r_len)]);
        }
        let opp = [-radial[0], -radial[1]];
        if arc_accepts(opp, start_angle, sweep) {
            consider(q, [center[0] + opp[0] * (radius / r_len), center[1] + opp[1] * (radius / r_len)]);
        }
    }
    for ep in [a, b] {
        consider(ep, point_to_arc(ep, center, radius, start_angle, sweep, arc_start, arc_end));
    }
    for ep in [arc_start, arc_end] {
        consider(point_to_segment(ep, a, b), ep);
    }
    best
}

type ArcTuple = ([f64; 2], f64, f64, f64, [f64; 2], [f64; 2]);

fn arc_arc_closest(first: ArcTuple, second: ArcTuple) -> (f64, [f64; 2], [f64; 2]) {
    let (c1, r1, s1, w1, a1, b1) = first;
    let (c2, r2, s2, w2, a2, b2) = second;
    let delta = sub(c2, c1);
    let center_dist = hypot(delta);
    // Concentric arcs: check angular overlap and return its midpoint.
    if center_dist <= 1e-6 {
        if let Some(mid_angle) = concentric_arc_overlap_midpoint(s1, w1, s2, w2) {
            let p1 = [c1[0] + r1 * mid_angle.cos(), c1[1] + r1 * mid_angle.sin()];
            let p2 = [c2[0] + r2 * mid_angle.cos(), c2[1] + r2 * mid_angle.sin()];
            return (dist(p1, p2), p1, p2);
        }
    } else {
        // Circle-circle intersections.
        let sum = r1 + r2;
        let diff = (r1 - r2).abs();
        if center_dist >= diff - 1e-6 && center_dist <= sum + 1e-6 {
            let u = [delta[0] / center_dist, delta[1] / center_dist];
            let along = (center_dist * center_dist + r1 * r1 - r2 * r2) / (2.0 * center_dist);
            let h = (r1 * r1 - along * along).max(0.0).sqrt();
            let perp = [-u[1], u[0]];
            for side in [-1.0, 1.0] {
                let pt = [c1[0] + u[0] * along + perp[0] * (h * side), c1[1] + u[1] * along + perp[1] * (h * side)];
                if arc_accepts(sub(pt, c1), s1, w1) && arc_accepts(sub(pt, c2), s2, w2) {
                    return (0.0, pt, pt);
                }
            }
        }
    }
    let mut best = (f64::INFINITY, a1, a2);
    let mut consider = |p1: [f64; 2], p2: [f64; 2]| {
        let d = dist(p1, p2);
        if d < best.0 {
            best = (d, p1, p2);
        }
    };
    if center_dist > 1e-6 {
        let u = [delta[0] / center_dist, delta[1] / center_dist];
        for sign1 in [-1.0, 1.0] {
            let dir1 = [u[0] * sign1, u[1] * sign1];
            if !arc_accepts(dir1, s1, w1) {
                continue;
            }
            let p1 = [c1[0] + dir1[0] * r1, c1[1] + dir1[1] * r1];
            for sign2 in [-1.0, 1.0] {
                let dir2 = [u[0] * sign2, u[1] * sign2];
                if !arc_accepts(dir2, s2, w2) {
                    continue;
                }
                let p2 = [c2[0] + dir2[0] * r2, c2[1] + dir2[1] * r2];
                consider(p1, p2);
            }
        }
    }
    for ep in [a1, b1] {
        consider(ep, point_to_arc(ep, c2, r2, s2, w2, a2, b2));
    }
    for ep in [a2, b2] {
        consider(point_to_arc(ep, c1, r1, s1, w1, a1, b1), ep);
    }
    best
}

fn concentric_arc_overlap_midpoint(s1: f64, w1: f64, s2: f64, w2: f64) -> Option<f64> {
    // Normalize each arc to [lo, hi] in [0, 2*TAU) with positive span.
    let norm = |s: f64, w: f64| -> (f64, f64) {
        if w >= 0.0 {
            let lo = s.rem_euclid(TAU);
            (lo, lo + w)
        } else {
            let lo = (s + w).rem_euclid(TAU);
            (lo, lo - w)
        }
    };
    let (a0, a1) = norm(s1, w1);
    let (b0, b1) = norm(s2, w2);
    for shift in [-TAU, 0.0, TAU] {
        let lo = a0.max(b0 + shift);
        let hi = a1.min(b1 + shift);
        if hi >= lo {
            return Some(0.5 * (lo + hi));
        }
    }
    None
}

fn point_to_segment(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    let ab = sub(b, a);
    let len_sq = dot(ab, ab);
    if len_sq <= 1e-18 {
        return a;
    }
    let t = (dot(sub(p, a), ab) / len_sq).clamp(0.0, 1.0);
    [a[0] + ab[0] * t, a[1] + ab[1] * t]
}

fn point_to_arc(p: [f64; 2], center: [f64; 2], radius: f64, start_angle: f64, sweep: f64, arc_start: [f64; 2], arc_end: [f64; 2]) -> [f64; 2] {
    let radial = sub(p, center);
    let r_len = hypot(radial);
    if r_len > 1e-9 && arc_accepts(radial, start_angle, sweep) {
        return [center[0] + radial[0] * (radius / r_len), center[1] + radial[1] * (radius / r_len)];
    }
    if dist(p, arc_start) <= dist(p, arc_end) { arc_start } else { arc_end }
}

fn arc_accepts(radial: [f64; 2], start_angle: f64, sweep: f64) -> bool {
    let angle = radial[1].atan2(radial[0]);
    let delta = ((angle - start_angle) * sweep.signum()).rem_euclid(TAU);
    let tol = 1e-9;
    delta <= sweep.abs() + tol || TAU - delta <= tol
}

fn segments_intersect(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> Option<[f64; 2]> {
    let ab = sub(b, a);
    let cd = sub(d, c);
    let denom = cross(ab, cd);
    if denom.abs() <= 1e-12 {
        return None;
    }
    let ac = sub(c, a);
    let t = cross(ac, cd) / denom;
    let u = cross(ac, ab) / denom;
    if (-1e-9..=1.0 + 1e-9).contains(&t) && (-1e-9..=1.0 + 1e-9).contains(&u) {
        let tc = t.clamp(0.0, 1.0);
        Some([a[0] + ab[0] * tc, a[1] + ab[1] * tc])
    } else {
        None
    }
}

/// Collect the deterministic sorted list of board object names whose copper meets `feature`.
async fn attribute_items(feature: &Regions, members: &[MemberRegion]) -> Vec<String> {
    yield_unit().await;
    let bounds = feature.bounds_nm();
    let mut names = BTreeSet::new();
    for exact in [true, false] {
        for member in members {
            yield_unit().await;
            if bounds.is_some_and(|b| !boxes_within(b, member.bounds, ATTRIBUTION_GAP_NM)) {
                continue;
            }
            if bounds.is_none() || !exact || feature.material_gap_nm(&member.region).ok().flatten().is_some_and(|gap| gap <= ATTRIBUTION_GAP_NM) {
                names.insert(member.name.clone());
            }
        }
        if !names.is_empty() {
            break;
        }
    }
    let mut items = Vec::with_capacity(names.len());
    while let Some(name) = names.pop_first() {
        yield_unit().await;
        items.push(name);
    }
    items
}

fn boxes_within(a: [f64; 4], b: [f64; 4], margin: f64) -> bool {
    a[0] <= b[2] + margin && b[0] <= a[2] + margin && a[1] <= b[3] + margin && b[1] <= a[3] + margin
}

fn point_in_bounds(p: [f64; 2], b: [f64; 4], margin: f64) -> bool {
    p[0] >= b[0] - margin && p[0] <= b[2] + margin && p[1] >= b[1] - margin && p[1] <= b[3] + margin
}

fn sub(a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    [a[0] - b[0], a[1] - b[1]]
}

fn dot(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn cross(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn hypot(a: [f64; 2]) -> f64 {
    a[0].hypot(a[1])
}

fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    hypot(sub(a, b))
}

fn point_round(p: [f64; 2]) -> Point {
    Point { x_nm: p[0].round() as i64, y_nm: p[1].round() as i64 }
}
