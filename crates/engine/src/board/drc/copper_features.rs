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
//! Every step of [`CopperFeatureCheck::step`] spends at most its caller-supplied budget in
//! bounded geometric units, so the resumable job matches the synchronous checker identically.

use super::{Findings, Kind, Point, Violation, mm};
use crate::board::{
    clearance::{BoardGeometry, ObjectKind, index::Tree},
    fill::Fill,
    geometry::Contour,
    rules::CopperFeatures,
    setup::LayerPurpose,
    user_artwork::CopperOwner,
    view::BoardView,
};
use pcbcraft_geometry::planar::{Boundary, Edge, Operation, Regions};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    f64::consts::TAU,
};
use uuid::Uuid;

/// How many spatial-tree candidates count as one work unit during per-layer clustering.
const CANDIDATES_PER_UNIT: usize = 32;
/// How much smaller each retry of a degenerate kernel opening makes the radius.
const OPENING_RETRY_STEP_NM: i64 = 1_000;
/// How many smaller radii are attempted before accepting an opening refusal.
const OPENING_RETRIES: i64 = 3;
/// Distance tolerance (in nanometres) for classifying a boundary edge of `R \ O` as lying on `∂O`.
const CONTACT_TOL_NM: f64 = 25.0;
/// Boundary-gap threshold (in nanometres) for attributing a member piece to an offending feature.
const ATTRIBUTION_GAP_NM: f64 = 100.0;
/// Number of binary-search erosion steps used to locate a sliver's medial core and exact width.
const SLIVER_SEARCH_STEPS: u8 = 10;
/// Tolerance (in nanometres) for strict `< limit` comparisons to avoid round-off false positives.
const WIDTH_TOL_NM: f64 = 0.5;

/// One copper layer to inspect, in deterministic stackup/setup order.
struct LayerInfo {
    id: Uuid,
    name: String,
}

/// Source identity of one copper piece on a layer.
enum PieceSource {
    /// Non-mechanical copper object from [`BoardGeometry::items`].
    Item(usize),
    /// Authored footprint net-tie copper polygon.
    NetTie { owner: String, points: Vec<[i64; 2]> },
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

/// A cluster of potentially touching copper pieces on one copper layer.
struct Cluster {
    pieces: Vec<Piece>,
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

/// Resumable binary-search state for measuring a copper sliver's exact width and interior point.
struct SliverSearch {
    /// Full parent copper island (used for exact wall margin measurement).
    parent: Regions,
    /// The sliver region being eroded (`parent` for an isolated island, or `C` for a wedge).
    target: Regions,
    /// Optional contact opening `O` (present only for a protruding wedge).
    opened: Option<Regions>,
    lo: i64,
    hi: i64,
    step: u8,
    best_core: Option<Regions>,
}

/// Active inspection state for one connected copper island `R` of the current cluster.
struct IslandWork {
    island: Regions,
    /// Cached opening for `min_connection_width_nm` (reused by sliver check when limits match).
    conn_opened: Option<OpenedIsland>,
    conn_phase: ConnPhase,
    sliver_phase: SliverPhase,
}

struct OpenedIsland {
    opened: Regions,
    opened_islands: Vec<Regions>,
    diff: Vec<DiffCandidate>,
}

enum ConnPhase {
    Done,
    Open,
    Inspect { opened: OpenedIsland, next: usize },
}

enum SliverPhase {
    Done,
    Open,
    InspectIsolated(SliverSearch),
    InspectDiff { opened: OpenedIsland, next: usize, active_search: Option<SliverSearch> },
}

/// Current cluster processing state.
struct ActiveCluster {
    pieces: Vec<Piece>,
    next_convert: usize,
    members: Vec<MemberRegion>,
    pending_union: VecDeque<Regions>,
    islands: Vec<Regions>,
    next_island: usize,
    island_work: Option<IslandWork>,
}

/// Layer-building state before clusters on the active layer are processed.
struct LayerBuild {
    pieces: Vec<Piece>,
    next_item: usize,
    next_zone: usize,
    next_zone_island: usize,
    tree: Option<Tree>,
    parent: Vec<usize>,
    cluster_piece: usize,
    pending_candidates: Vec<usize>,
    candidate_offset: usize,
}

/// Net-tie copper artwork collected once per check when any footprint defines net ties.
struct NetTieArtwork {
    layer: Uuid,
    owner: String,
    points: Vec<[i64; 2]>,
    bounds: [f64; 4],
}

/// Resumable copper-feature DRC pass.
///
/// With both rules unset (or zero), no layer geometry is captured and [`Self::step`] finishes
/// immediately on its first call.
pub(super) struct CopperFeatureCheck {
    min_connection_width_nm: Option<i64>,
    min_copper_sliver_nm: Option<i64>,
    layers: Vec<LayerInfo>,
    net_ties: Vec<NetTieArtwork>,
    layer_idx: usize,
    build: Option<LayerBuild>,
    clusters: Vec<Cluster>,
    cluster_idx: usize,
    active: Option<ActiveCluster>,
}

impl CopperFeatureCheck {
    /// Prepare a copper-feature pass from the checked board view and effective rules.
    pub(super) fn new(view: BoardView<'_>, rules: &CopperFeatures) -> Self {
        let min_connection_width_nm = rules.min_connection_width_nm.filter(|&v| v > 0);
        let min_copper_sliver_nm = rules.min_copper_sliver_nm.filter(|&v| v > 0);
        if min_connection_width_nm.is_none() && min_copper_sliver_nm.is_none() {
            return Self {
                min_connection_width_nm: None,
                min_copper_sliver_nm: None,
                layers: Vec::new(),
                net_ties: Vec::new(),
                layer_idx: 0,
                build: None,
                clusters: Vec::new(),
                cluster_idx: 0,
                active: None,
            };
        }
        let layers: Vec<LayerInfo> = view
            .layers()
            .into_iter()
            .filter(|layer| layer.purpose == LayerPurpose::Copper)
            .map(|layer| LayerInfo { id: layer.id, name: layer.name })
            .collect();
        let net_ties = collect_net_ties(view);
        Self {
            min_connection_width_nm,
            min_copper_sliver_nm,
            layers,
            net_ties,
            layer_idx: 0,
            build: None,
            clusters: Vec::new(),
            cluster_idx: 0,
            active: None,
        }
    }

    /// Progress denominator for `CheckProgress`.
    pub(super) fn len(&self) -> usize {
        self.layers.len().max(1)
    }

    /// Progress numerator for `CheckProgress`.
    pub(super) fn done(&self) -> usize {
        self.layer_idx.min(self.layers.len())
    }

    /// Advance by at most `budget` bounded work units. Returns `true` when every copper layer
    /// has been checked.
    pub(super) fn step(&mut self, geometry: &BoardGeometry, fill: Option<&Fill>, budget: usize, found: &mut Findings) -> bool {
        if self.min_connection_width_nm.is_none() && self.min_copper_sliver_nm.is_none() {
            return true;
        }
        let mut remaining = budget;
        while remaining > 0 {
            if self.layer_idx >= self.layers.len() {
                return true;
            }
            if let Some(mut active) = self.active.take() {
                let done = self.step_active_cluster(&mut active, geometry, fill, &mut remaining, found);
                if done {
                    self.cluster_idx += 1;
                } else {
                    self.active = Some(active);
                }
                continue;
            }
            if self.cluster_idx < self.clusters.len() {
                let cluster = std::mem::replace(&mut self.clusters[self.cluster_idx], Cluster { pieces: Vec::new() });
                self.active = Some(ActiveCluster {
                    pieces: cluster.pieces,
                    next_convert: 0,
                    members: Vec::new(),
                    pending_union: VecDeque::new(),
                    islands: Vec::new(),
                    next_island: 0,
                    island_work: None,
                });
                continue;
            }
            if !self.clusters.is_empty() && self.cluster_idx >= self.clusters.len() {
                self.clusters.clear();
                self.cluster_idx = 0;
                self.layer_idx += 1;
                continue;
            }
            if let Some(mut build) = self.build.take() {
                let done = self.step_build_layer(&mut build, geometry, fill, &mut remaining);
                if done {
                    self.clusters = finalize_clusters(build.pieces, &mut build.parent);
                    self.cluster_idx = 0;
                    if self.clusters.is_empty() {
                        self.layer_idx += 1;
                    }
                } else {
                    self.build = Some(build);
                }
                continue;
            }
            self.build = Some(LayerBuild {
                pieces: Vec::new(),
                next_item: 0,
                next_zone: 0,
                next_zone_island: 0,
                tree: None,
                parent: Vec::new(),
                cluster_piece: 0,
                pending_candidates: Vec::new(),
                candidate_offset: 0,
            });
            remaining = remaining.saturating_sub(1);
        }
        self.layer_idx >= self.layers.len()
    }

    /// Collect pieces for the current layer and build spatial clusters within `remaining`.
    fn step_build_layer(&self, build: &mut LayerBuild, geometry: &BoardGeometry, fill: Option<&Fill>, remaining: &mut usize) -> bool {
        let layer_id = self.layers[self.layer_idx].id;
        // Phase 1: collect geometry items on this layer.
        while *remaining > 0 && build.next_item < geometry.items.len() {
            let idx = build.next_item;
            build.next_item += 1;
            *remaining -= 1;
            let item = &geometry.items[idx];
            if !item.mechanical && item.layers.contains(&layer_id) {
                build.pieces.push(Piece {
                    source: PieceSource::Item(idx),
                    bounds: item.contour.bounds(),
                    item_island: Some(item.island),
                });
            }
        }
        if build.next_item < geometry.items.len() {
            return false;
        }
        // Phase 2: collect filled zone islands on this layer.
        if let Some(fill) = fill {
            while *remaining > 0 && build.next_zone < fill.zones.len() {
                let z = &fill.zones[build.next_zone];
                if z.layer != layer_id || build.next_zone_island >= z.islands.len() {
                    build.next_zone += 1;
                    build.next_zone_island = 0;
                    *remaining -= 1;
                    continue;
                }
                let island_idx = build.next_zone_island;
                build.next_zone_island += 1;
                *remaining -= 1;
                if let Some(bounds) = z.islands[island_idx].region.bounds_nm() {
                    build.pieces.push(Piece {
                        source: PieceSource::ZoneIsland { zone_id: z.id, zone_idx: build.next_zone, island_idx },
                        bounds,
                        item_island: None,
                    });
                }
            }
            if build.next_zone < fill.zones.len() {
                return false;
            }
        }
        // Phase 3: add net-tie artwork on this layer and build spatial tree once.
        if build.tree.is_none() {
            if *remaining == 0 {
                return false;
            }
            *remaining -= 1;
            for tie in &self.net_ties {
                if tie.layer == layer_id {
                    build.pieces.push(Piece {
                        source: PieceSource::NetTie { owner: tie.owner.clone(), points: tie.points.clone() },
                        bounds: tie.bounds,
                        item_island: None,
                    });
                }
            }
            let bounds: Vec<[f64; 4]> = build.pieces.iter().map(|piece| piece.bounds).collect();
            build.parent = (0..build.pieces.len()).collect();
            build.tree = Some(Tree::new(bounds));
            if build.pieces.is_empty() {
                return true;
            }
        }
        let Some(tree) = build.tree.as_ref() else {
            return true;
        };
        // Phase 4: union potentially touching pieces using bounded candidate batches.
        while *remaining > 0 && build.cluster_piece < build.pieces.len() {
            let p = build.cluster_piece;
            if build.pending_candidates.is_empty() && build.candidate_offset == 0 {
                let candidates = tree.candidates(build.pieces[p].bounds, 1.0);
                let cost = candidates.len().div_ceil(CANDIDATES_PER_UNIT).max(1);
                *remaining = remaining.saturating_sub(cost);
                build.pending_candidates = candidates;
                if build.pending_candidates.is_empty() {
                    build.cluster_piece += 1;
                    continue;
                }
            }
            while *remaining > 0 && build.candidate_offset < build.pending_candidates.len() {
                let q = build.pending_candidates[build.candidate_offset];
                build.candidate_offset += 1;
                *remaining -= 1;
                if q <= p {
                    continue;
                }
                if pieces_may_connect(&build.pieces[p], &build.pieces[q], fill) {
                    uf_union(&mut build.parent, p, q);
                }
            }
            if build.candidate_offset >= build.pending_candidates.len() {
                build.pending_candidates.clear();
                build.candidate_offset = 0;
                build.cluster_piece += 1;
            }
        }
        build.cluster_piece >= build.pieces.len()
    }

    /// Convert, union and inspect one cluster within `remaining`.
    fn step_active_cluster(
        &self,
        active: &mut ActiveCluster,
        geometry: &BoardGeometry,
        fill: Option<&Fill>,
        remaining: &mut usize,
        found: &mut Findings,
    ) -> bool {
        let max_limit = self.min_connection_width_nm.unwrap_or(0).max(self.min_copper_sliver_nm.unwrap_or(0));
        // Fast path: single simple convex primitive that is at least as wide as every active limit.
        if active.next_convert == 0
            && active.pieces.len() == 1
            && let PieceSource::Item(idx) = active.pieces[0].source
            && let Some(width) = simple_convex_min_width(&geometry.items[idx].contour)
            && width + WIDTH_TOL_NM >= max_limit as f64
        {
            *remaining = remaining.saturating_sub(1);
            return true;
        }
        // Step 1: convert each cluster member to planar Regions (1 per budget unit).
        while *remaining > 0 && active.next_convert < active.pieces.len() {
            let idx = active.next_convert;
            active.next_convert += 1;
            *remaining -= 1;
            if let Some(member) = convert_piece(&active.pieces[idx], geometry, fill) {
                active.pending_union.push_back(member.region.clone());
                active.members.push(member);
            }
        }
        if active.next_convert < active.pieces.len() {
            return false;
        }
        if active.pending_union.is_empty() && active.islands.is_empty() && active.island_work.is_none() {
            return true;
        }
        // Step 2: balanced binary-tree FIFO union (1 boolean union per budget unit).
        while *remaining > 0 && active.pending_union.len() > 1 {
            *remaining -= 1;
            if let (Some(a), Some(b)) = (active.pending_union.pop_front(), active.pending_union.pop_front()) {
                match a.boolean(&b, Operation::Union) {
                    Ok(united) => active.pending_union.push_back(united),
                    Err(_) => {
                        // Fall back to inspecting the two pieces separately rather than dropping them.
                        active.islands.extend(a.islands());
                        active.islands.extend(b.islands());
                    }
                }
            }
        }
        if active.pending_union.len() > 1 {
            return false;
        }
        if let Some(united) = active.pending_union.pop_front() {
            active.islands.extend(united.islands());
        }
        // Step 3: inspect each connected planar island of this cluster.
        while *remaining > 0 {
            if let Some(mut work) = active.island_work.take() {
                let done = self.step_island_work(&mut work, &active.members, remaining, found);
                if !done {
                    active.island_work = Some(work);
                    return false;
                }
                active.next_island += 1;
                continue;
            }
            if active.next_island >= active.islands.len() {
                return true;
            }
            let island = std::mem::take(&mut active.islands[active.next_island]);
            let conn_phase = if self.min_connection_width_nm.is_some() { ConnPhase::Open } else { ConnPhase::Done };
            let sliver_phase = if self.min_copper_sliver_nm.is_some() { SliverPhase::Open } else { SliverPhase::Done };
            active.island_work = Some(IslandWork { island, conn_opened: None, conn_phase, sliver_phase });
        }
        false
    }

    /// Inspect one connected copper island for both minimum connection width and copper slivers.
    fn step_island_work(
        &self,
        work: &mut IslandWork,
        members: &[MemberRegion],
        remaining: &mut usize,
        found: &mut Findings,
    ) -> bool {
        let layer_name = &self.layers[self.layer_idx].name;
        let same_limit = self.min_connection_width_nm.is_some() && self.min_connection_width_nm == self.min_copper_sliver_nm;

        // 1. Minimum connection width phase.
        while *remaining > 0 {
            match &mut work.conn_phase {
                ConnPhase::Done => break,
                ConnPhase::Open => {
                    *remaining -= 1;
                    let Some(limit) = self.min_connection_width_nm else {
                        work.conn_phase = ConnPhase::Done;
                        break;
                    };
                    let Some(opened) = open_and_diff(&work.island, limit) else {
                        work.conn_phase = ConnPhase::Done;
                        break;
                    };
                    if same_limit {
                        work.conn_opened = Some(OpenedIsland {
                            opened: opened.opened.clone(),
                            opened_islands: opened.opened_islands.clone(),
                            diff: opened.diff.iter().map(|d| DiffCandidate { component: d.component.clone() }).collect(),
                        });
                    }
                    if opened.opened.is_empty() || opened.diff.is_empty() {
                        work.conn_phase = ConnPhase::Done;
                    } else {
                        work.conn_phase = ConnPhase::Inspect { opened, next: 0 };
                    }
                }
                ConnPhase::Inspect { opened, next } => {
                    let Some(limit) = self.min_connection_width_nm else {
                        work.conn_phase = ConnPhase::Done;
                        break;
                    };
                    if *next >= opened.diff.len() {
                        work.conn_phase = ConnPhase::Done;
                        break;
                    }
                    let idx = *next;
                    *next += 1;
                    *remaining -= 1;
                    let candidate = &opened.diff[idx].component;
                    if let Some((width_nm, at)) = measure_neck(&work.island, &opened.opened, &opened.opened_islands, candidate, members, limit) {
                        let items = attribute_items(candidate, members);
                        found.push(Violation {
                            kind: Kind::ConnectionWidth,
                            message: format!(
                                "Copper connection width {} on {layer_name} is below the {} rule",
                                mm(width_nm),
                                mm(limit as f64)
                            ),
                            at,
                            items,
                            nets: Vec::new(),
                        });
                    }
                }
            }
        }
        if !matches!(work.conn_phase, ConnPhase::Done) {
            return false;
        }

        // 2. Copper sliver phase.
        while *remaining > 0 {
            match &mut work.sliver_phase {
                SliverPhase::Done => return true,
                SliverPhase::Open => {
                    *remaining -= 1;
                    let Some(limit) = self.min_copper_sliver_nm else {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    };
                    let opened = if let Some(reused) = work.conn_opened.take() {
                        reused
                    } else if let Some(computed) = open_and_diff(&work.island, limit) {
                        computed
                    } else {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    };
                    if opened.opened.is_empty() {
                        // Entire copper island is narrower than the sliver limit (isolated strip/wedge).
                        let r_hi = opening_radius(limit).max(1);
                        work.sliver_phase = SliverPhase::InspectIsolated(SliverSearch {
                            parent: work.island.clone(),
                            target: work.island.clone(),
                            opened: None,
                            lo: 0,
                            hi: r_hi,
                            step: 0,
                            best_core: None,
                        });
                    } else if opened.diff.is_empty() {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    } else {
                        work.sliver_phase = SliverPhase::InspectDiff { opened, next: 0, active_search: None };
                    }
                }
                SliverPhase::InspectIsolated(search) => {
                    let Some(limit) = self.min_copper_sliver_nm else {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    };
                    if !step_sliver_search(search, remaining) {
                        return false;
                    }
                    if let Some((width_nm, at)) = finish_sliver_search(search, limit) {
                        let items = attribute_items(&work.island, members);
                        found.push(Violation {
                            kind: Kind::CopperSliver,
                            message: format!(
                                "Copper sliver width {} on {layer_name} is below the {} rule",
                                mm(width_nm),
                                mm(limit as f64)
                            ),
                            at,
                            items,
                            nets: Vec::new(),
                        });
                    }
                    work.sliver_phase = SliverPhase::Done;
                    return true;
                }
                SliverPhase::InspectDiff { opened, next, active_search } => {
                    let Some(limit) = self.min_copper_sliver_nm else {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    };
                    if let Some(search) = active_search {
                        if !step_sliver_search(search, remaining) {
                            return false;
                        }
                        if let Some((width_nm, at)) = finish_sliver_search(search, limit) {
                            let items = attribute_items(&search.target, members);
                            found.push(Violation {
                                kind: Kind::CopperSliver,
                                message: format!(
                                    "Copper sliver width {} on {layer_name} is below the {} rule",
                                    mm(width_nm),
                                    mm(limit as f64)
                                ),
                                at,
                                items,
                                nets: Vec::new(),
                            });
                        }
                        *active_search = None;
                        continue;
                    }
                    if *next >= opened.diff.len() {
                        work.sliver_phase = SliverPhase::Done;
                        return true;
                    }
                    let idx = *next;
                    *next += 1;
                    *remaining -= 1;
                    let candidate = &opened.diff[idx].component;
                    if is_protruding_sliver(&opened.opened, &opened.opened_islands, candidate, members, limit) {
                        let r_hi = opening_radius(limit).max(1);
                        *active_search = Some(SliverSearch {
                            parent: work.island.clone(),
                            target: candidate.clone(),
                            opened: Some(opened.opened.clone()),
                            lo: 0,
                            hi: r_hi,
                            step: 0,
                            best_core: None,
                        });
                    }
                }
            }
        }
        matches!(work.sliver_phase, SliverPhase::Done)
    }
}

/// Collect authored footprint net-tie copper paths once per check when any definition has ties.
fn collect_net_ties(view: BoardView<'_>) -> Vec<NetTieArtwork> {
    let board = &view.project().board;
    if !board.definitions.values().any(|definition| !definition.net_ties.is_empty()) {
        return Vec::new();
    }
    let mut ties = Vec::new();
    for footprint in view.footprints() {
        for graphic in footprint.user_graphics {
            if !matches!(graphic.copper_owner, Some(CopperOwner::NetTie { .. })) || graphic.points.len() < 3 {
                continue;
            }
            let points: Vec<[i64; 2]> = graphic.points.iter().map(|p| [p.x_nm, p.y_nm]).collect();
            let Some(bounds) = points_bounds(&points) else { continue };
            ties.push(NetTieArtwork { layer: graphic.layer, owner: footprint.id.clone(), points, bounds });
        }
    }
    ties
}

fn points_bounds(points: &[[i64; 2]]) -> Option<[f64; 4]> {
    let &[first_x, first_y] = points.first()?;
    let mut bounds = [first_x as f64, first_y as f64, first_x as f64, first_y as f64];
    for &[x, y] in &points[1..] {
        bounds[0] = bounds[0].min(x as f64);
        bounds[1] = bounds[1].min(y as f64);
        bounds[2] = bounds[2].max(x as f64);
        bounds[3] = bounds[3].max(y as f64);
    }
    Some(bounds)
}

/// Whether two spatially overlapping pieces on one copper layer can physically touch.
fn pieces_may_connect(a: &Piece, b: &Piece, fill: Option<&Fill>) -> bool {
    match (&a.source, &b.source) {
        (PieceSource::Item(_), PieceSource::Item(_)) => a.item_island == b.item_island,
        (PieceSource::Item(item_idx), PieceSource::ZoneIsland { zone_idx, island_idx, .. })
        | (PieceSource::ZoneIsland { zone_idx, island_idx, .. }, PieceSource::Item(item_idx)) => fill
            .and_then(|f| f.zones.get(*zone_idx))
            .and_then(|z| z.islands.get(*island_idx))
            .is_some_and(|island| island.contacts.contains(item_idx)),
        // Overlapping zones on the same layer or net-tie artwork are grouped; `Regions::islands()`
        // separates any non-touching parts cleanly.
        _ => true,
    }
}

fn uf_find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        if ra < rb {
            parent[rb] = ra;
        } else {
            parent[ra] = rb;
        }
    }
}

fn finalize_clusters(pieces: Vec<Piece>, parent: &mut [usize]) -> Vec<Cluster> {
    let mut groups: BTreeMap<usize, Vec<Piece>> = BTreeMap::new();
    for (idx, piece) in pieces.into_iter().enumerate() {
        let root = uf_find(parent, idx);
        groups.entry(root).or_default().push(piece);
    }
    groups.into_values().map(|pieces| Cluster { pieces }).collect()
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
            let rect = (l0 - l2).abs() <= 1e-3 * scale
                && (l1 - l3).abs() <= 1e-3 * scale
                && (e0.0 * e1.0 + e0.1 * e1.1).abs() <= 1e-3 * l0 * l1;
            rect.then_some(l0.min(l1) + 2.0 * radius)
        }
        _ => None,
    }
}

/// Convert one cluster piece to planar `Regions`.
fn convert_piece(piece: &Piece, geometry: &BoardGeometry, fill: Option<&Fill>) -> Option<MemberRegion> {
    match &piece.source {
        PieceSource::Item(idx) => {
            let item = geometry.items.get(*idx)?;
            let region = contour_to_region(&item.contour)?;
            let bounds = region.bounds_nm().unwrap_or(piece.bounds);
            let pad_or_via_anchor =
                matches!(item.kind, ObjectKind::Pad | ObjectKind::Via).then_some([item.at.x_nm as f64, item.at.y_nm as f64]);
            Some(MemberRegion { name: item.name.clone(), region, bounds, pad_or_via_anchor })
        }
        PieceSource::NetTie { owner, points } => {
            let region = Regions::polygon(points).ok()?;
            if region.is_empty() {
                return None;
            }
            let bounds = region.bounds_nm().unwrap_or(piece.bounds);
            Some(MemberRegion { name: owner.clone(), region, bounds, pad_or_via_anchor: None })
        }
        PieceSource::ZoneIsland { zone_id, zone_idx, island_idx } => {
            let island = fill?.zones.get(*zone_idx)?.islands.get(*island_idx)?;
            if island.region.is_empty() {
                return None;
            }
            let bounds = island.region.bounds_nm().unwrap_or(piece.bounds);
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

/// Largest whole-nanometre erosion radius that preserves features of exact width `limit_nm`
/// with a >= 2 nm core (matching zone fill's `open_to_width`).
fn opening_radius(limit_nm: i64) -> i64 {
    ((limit_nm - 2) / 2).max(0)
}

/// Morphologically open `island` at `limit_nm` and compute its difference `island \ opened`.
fn open_and_diff(island: &Regions, limit_nm: i64) -> Option<OpenedIsland> {
    let radius = opening_radius(limit_nm);
    if radius <= 0 {
        return None;
    }
    let mut opened = None;
    for attempt in 0..=OPENING_RETRIES {
        let r = radius - attempt * OPENING_RETRY_STEP_NM;
        if r <= 0 {
            break;
        }
        let Ok(core) = island.offset_line_arc(-r) else { continue };
        if core.is_empty() {
            opened = Some(core);
            break;
        }
        let Ok(grown) = core.offset_line_arc(r) else { continue };
        let Ok(clipped) = grown.boolean(island, Operation::Intersection) else { continue };
        opened = Some(clipped);
        break;
    }
    let opened = opened?;
    if opened.is_empty() {
        return Some(OpenedIsland { opened, opened_islands: Vec::new(), diff: Vec::new() });
    }
    let opened_islands: Vec<Regions> = opened.islands().collect();
    let diff_region = island.boolean(&opened, Operation::Difference).ok()?;
    let diff = diff_region.islands().map(|component| DiffCandidate { component }).collect();
    Some(OpenedIsland { opened, opened_islands, diff })
}

/// Directed boundary segment in nanometres (line or circular arc).
#[derive(Clone, Copy)]
enum GeomEdge {
    Line([f64; 2], [f64; 2]),
    Arc { center: [f64; 2], radius: f64, start_angle: f64, sweep: f64, start: [f64; 2], end: [f64; 2] },
}

impl GeomEdge {
    fn from_boundary_loop(edges: &[Edge]) -> Vec<Self> {
        let n = edges.len();
        if n == 0 {
            return Vec::new();
        }
        let start_of = |e: Edge| match e {
            Edge::Line { start_nm } | Edge::Arc { start_nm, .. } => start_nm,
        };
        let mut out = Vec::with_capacity(n);
        for (i, &edge) in edges.iter().enumerate() {
            let end = start_of(edges[(i + 1) % n]);
            match edge {
                Edge::Line { start_nm } => out.push(Self::Line(start_nm, end)),
                Edge::Arc { start_nm, center_nm, radius_nm, sweep_rad } => {
                    let start_angle = (start_nm[1] - center_nm[1]).atan2(start_nm[0] - center_nm[0]);
                    out.push(Self::Arc { center: center_nm, radius: radius_nm, start_angle, sweep: sweep_rad, start: start_nm, end });
                }
            }
        }
        out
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

fn classify_edge(edge: GeomEdge, opened: &Regions, opened_islands: &[Regions]) -> EdgeTag {
    let samples = [edge.sample(0.25), edge.sample(0.5), edge.sample(0.75)];
    let on_opened = samples.iter().all(|&pt| opened.signed_point_margin_nm(pt).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM));
    if !on_opened {
        return EdgeTag::Free;
    }
    if opened_islands.len() <= 1 {
        return EdgeTag::Contact(0);
    }
    let mid = samples[1];
    let mut best_idx = 0;
    let mut best_margin = f64::INFINITY;
    for (idx, island) in opened_islands.iter().enumerate() {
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

fn partition_boundary(boundary: &Boundary, opened: &Regions, opened_islands: &[Regions]) -> BoundaryPartition {
    let edges = GeomEdge::from_boundary_loop(&boundary.outer);
    if edges.is_empty() {
        return BoundaryPartition { contact_runs: 0, contact_endpoints: Vec::new(), free_walls: Vec::new() };
    }
    let mut tagged: Vec<(EdgeTag, GeomEdge)> = edges
        .into_iter()
        .filter(|e| e.length() > 1e-3)
        .map(|e| (classify_edge(e, opened, opened_islands), e))
        .collect();
    if tagged.is_empty() {
        return BoundaryPartition { contact_runs: 0, contact_endpoints: Vec::new(), free_walls: Vec::new() };
    }
    // Rotate so index 0 starts a new run (if not all edges have the same tag).
    if let Some(change) = (1..tagged.len()).find(|&i| tagged[i].0 != tagged[i - 1].0) {
        tagged.rotate_left(change);
    }
    let mut runs: Vec<(EdgeTag, Vec<GeomEdge>)> = Vec::new();
    for (tag, edge) in tagged {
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
                if next_idx != i && matches!(runs[next_idx].0, EdgeTag::Contact(_)) && runs[next_idx].0 != tag {
                    if let Some(last) = run_edges.last() {
                        let v = last.end();
                        free_walls.push(vec![GeomEdge::Line(v, v)]);
                    }
                }
            }
            EdgeTag::Free => {
                free_walls.push(run_edges.clone());
            }
        }
    }
    // Any hole inside `C` contributes its free edges as an additional wall.
    for hole in &boundary.holes {
        let hole_edges: Vec<GeomEdge> = GeomEdge::from_boundary_loop(hole)
            .into_iter()
            .filter(|&e| e.length() > 1e-3 && matches!(classify_edge(e, opened, opened_islands), EdgeTag::Free))
            .collect();
        if !hole_edges.is_empty() {
            free_walls.push(hole_edges);
        }
    }
    BoundaryPartition { contact_runs, contact_endpoints, free_walls }
}

/// Measure a candidate component `C ⊂ R \ O` as a connection-width neck.
/// Returns `Some((measured_width_nm, narrowest_point))` when `C` is a neck strictly narrower
/// than `limit_nm`.
fn measure_neck(
    parent: &Regions,
    opened: &Regions,
    opened_islands: &[Regions],
    candidate: &Regions,
    members: &[MemberRegion],
    limit_nm: i64,
) -> Option<(f64, Point)> {
    let boundaries = candidate.boundaries().ok()?;
    let boundary = boundaries.first()?;
    let part = partition_boundary(boundary, opened, opened_islands);

    // Case 1: Classic neck / bridge (touches `O` along >= 2 separate contact runs -> >= 2 free walls).
    if part.contact_runs >= 2 && part.free_walls.len() >= 2 {
        let mut best: Option<(f64, [f64; 2])> = None;
        for i in 0..part.free_walls.len() {
            for j in (i + 1)..part.free_walls.len() {
                if let Some((d, mid)) = wall_pair_closest(&part.free_walls[i], &part.free_walls[j], parent) {
                    if best.is_none_or(|(best_d, _)| d < best_d) {
                        best = Some((d, mid));
                    }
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
    if part.contact_runs == 1 && part.contact_endpoints.len() == 2 && contains_detached_pad_or_via(candidate, opened, members) {
        let entry_a = part.contact_endpoints[0];
        let entry_b = part.contact_endpoints[1];
        let entry_width = dist(entry_a, entry_b);
        let entry_mid = [(entry_a[0] + entry_b[0]) * 0.5, (entry_a[1] + entry_b[1]) * 0.5];
        // Also check the narrowest cross-section along the free wall if the neck pinches further
        // before reaching the pad/via.
        let mut best_w = entry_width;
        let mut best_pt = entry_mid;
        if let Some(wall) = part.free_walls.first() {
            if let Some((pinch_w, pinch_pt)) = narrowest_peninsula_throat(wall, entry_a, entry_b, parent)
                && pinch_w < best_w
            {
                best_w = pinch_w;
                best_pt = pinch_pt;
            }
        }
        if best_w + WIDTH_TOL_NM < limit_nm as f64 {
            return Some((best_w, point_round(best_pt)));
        }
    }
    None
}

/// Whether `candidate` contains the anchor of a pad or via that does not itself survive in `O`.
fn contains_detached_pad_or_via(candidate: &Regions, opened: &Regions, members: &[MemberRegion]) -> bool {
    let Some(c_bounds) = candidate.bounds_nm() else { return false };
    for member in members {
        let Some(anchor) = member.pad_or_via_anchor else { continue };
        if !point_in_bounds(anchor, c_bounds, 100.0) {
            continue;
        }
        let in_candidate = candidate.signed_point_margin_nm(anchor).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
        if !in_candidate {
            continue;
        }
        let in_opened = opened.signed_point_margin_nm(anchor).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
        if !in_opened {
            return true;
        }
    }
    false
}

/// For a single-contact peninsula containing a detached pad/via, find any throat narrower than
/// the contact chord by splitting the free wall at its point farthest from the contact.
fn narrowest_peninsula_throat(wall: &[GeomEdge], entry_a: [f64; 2], entry_b: [f64; 2], parent: &Regions) -> Option<(f64, [f64; 2])> {
    if wall.len() < 3 {
        return None;
    }
    let entry_mid = [(entry_a[0] + entry_b[0]) * 0.5, (entry_a[1] + entry_b[1]) * 0.5];
    let (far_idx, _) = wall
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| dist(a.sample(0.5), entry_mid).total_cmp(&dist(b.sample(0.5), entry_mid)))?;
    if far_idx == 0 || far_idx + 1 >= wall.len() {
        return None;
    }
    // Exclude the edge at `far_idx` itself so adjacent edges meeting at the far end don't read 0.
    let left = &wall[..far_idx];
    let right = &wall[far_idx + 1..];
    wall_pair_closest(left, right, parent)
}

/// Whether a single-contact component `C ⊂ R \ O` is a protruding copper sliver/wedge rather
/// than a normal corner cap (90°, 135°, 45° corners protrude at most `1.613 * r < 2 * r = limit`).
fn is_protruding_sliver(
    opened: &Regions,
    opened_islands: &[Regions],
    candidate: &Regions,
    members: &[MemberRegion],
    limit_nm: i64,
) -> bool {
    let Ok(boundaries) = candidate.boundaries() else { return false };
    let Some(boundary) = boundaries.first() else { return false };
    let part = partition_boundary(boundary, opened, opened_islands);
    if part.contact_runs != 1 {
        return false;
    }
    if contains_detached_pad_or_via(candidate, opened, members) {
        return false;
    }
    let mut max_protrusion = 0.0_f64;
    for wall in &part.free_walls {
        for &edge in wall {
            for pt in [edge.start(), edge.sample(0.5), edge.end()] {
                if let Ok(Some(margin)) = opened.signed_point_margin_nm(pt) {
                    max_protrusion = max_protrusion.max(margin);
                }
            }
        }
    }
    max_protrusion > limit_nm as f64
}

/// Advance one binary-search erosion step for a sliver (`1` kernel erosion = `1` budget unit).
fn step_sliver_search(search: &mut SliverSearch, remaining: &mut usize) -> bool {
    while *remaining > 0 && search.step < SLIVER_SEARCH_STEPS && search.lo + 1 < search.hi {
        *remaining -= 1;
        search.step += 1;
        let mid = search.lo + (search.hi - search.lo) / 2;
        if mid <= 0 {
            break;
        }
        match search.target.offset_line_arc(-mid) {
            Ok(core) if !core.is_empty() => {
                search.lo = mid;
                search.best_core = Some(core);
            }
            _ => {
                search.hi = mid;
            }
        }
    }
    search.step >= SLIVER_SEARCH_STEPS || search.lo + 1 >= search.hi
}

/// Extract the exact measured width and strictly-interior marker point once binary search finishes.
fn finish_sliver_search(search: &SliverSearch, limit_nm: i64) -> Option<(f64, Point)> {
    let probe_region = search.best_core.as_ref().unwrap_or(&search.target);
    let pt = interior_point(probe_region).or_else(|| interior_point(&search.target))?;
    // Measure exact distance to the full parent copper boundary `∂R`.
    let margin = search.parent.signed_point_margin_nm(pt).ok().flatten()?;
    let width_nm = (-margin * 2.0).max(0.0);
    if width_nm + WIDTH_TOL_NM >= limit_nm as f64 {
        return None;
    }
    // Ensure protruding slivers report a point strictly inside `target` (outside `opened`).
    if let Some(opened) = &search.opened
        && opened.signed_point_margin_nm(pt).ok().flatten().is_some_and(|m| m < -CONTACT_TOL_NM)
    {
        return None;
    }
    Some((width_nm, point_round(pt)))
}

/// Return a point strictly inside `region` (exact center when inside, otherwise horizontal
/// scanline midpoint over the widest interior chord).
fn interior_point(region: &Regions) -> Option<[f64; 2]> {
    let [min_x, min_y, max_x, max_y] = region.bounds_nm()?;
    let center = [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5];
    if region.signed_point_margin_nm(center).ok().flatten().is_some_and(|m| m < 0.0) {
        return Some(center);
    }
    let boundaries = region.boundaries().ok()?;
    let all_edges: Vec<GeomEdge> = boundaries
        .iter()
        .flat_map(|b| std::iter::once(&b.outer).chain(b.holes.iter()))
        .flat_map(|lp| GeomEdge::from_boundary_loop(lp))
        .collect();
    for fraction in [0.5, 0.25, 0.75, 0.375, 0.625, 0.125, 0.875] {
        let y = min_y + (max_y - min_y) * fraction;
        let mut xs = Vec::new();
        for &edge in &all_edges {
            horizontal_crossings(edge, y, &mut xs);
        }
        xs.sort_by(f64::total_cmp);
        let mut best: Option<(f64, [f64; 2])> = None;
        for pair in xs.chunks_exact(2) {
            let span = pair[1] - pair[0];
            if span <= 0.0 {
                continue;
            }
            let cand = [(pair[0] + pair[1]) * 0.5, y];
            if region.signed_point_margin_nm(cand).ok().flatten().is_some_and(|m| m < 0.0)
                && best.is_none_or(|(best_span, _)| span > best_span)
            {
                best = Some((span, cand));
            }
        }
        if let Some((_, pt)) = best {
            return Some(pt);
        }
    }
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
fn wall_pair_closest(a: &[GeomEdge], b: &[GeomEdge], parent: &Regions) -> Option<(f64, [f64; 2])> {
    let mut best: Option<(f64, [f64; 2])> = None;
    for &e1 in a {
        for &e2 in b {
            let (d, p1, p2) = edge_pair_closest(e1, e2);
            if best.is_some_and(|(best_d, _)| d >= best_d) {
                continue;
            }
            let mid = [(p1[0] + p2[0]) * 0.5, (p1[1] + p2[1]) * 0.5];
            let inside = parent.signed_point_margin_nm(mid).ok().flatten().is_some_and(|m| m <= CONTACT_TOL_NM);
            if inside {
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
    if len_ab > 1e-9 && len_cd > 1e-9 && cross(ab, cd).abs() <= 1e-6 * len_ab * len_cd {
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
    let candidates = [
        (a, point_to_segment(a, c, d)),
        (b, point_to_segment(b, c, d)),
        (point_to_segment(c, a, b), c),
        (point_to_segment(d, a, b), d),
    ];
    let mut best = (dist(candidates[0].0, candidates[0].1), candidates[0].0, candidates[0].1);
    for (p1, p2) in candidates.into_iter().skip(1) {
        let d = dist(p1, p2);
        if d < best.0 {
            best = (d, p1, p2);
        }
    }
    best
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

fn point_to_arc(
    p: [f64; 2],
    center: [f64; 2],
    radius: f64,
    start_angle: f64,
    sweep: f64,
    arc_start: [f64; 2],
    arc_end: [f64; 2],
) -> [f64; 2] {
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
fn attribute_items(feature: &Regions, members: &[MemberRegion]) -> Vec<String> {
    let Some(f_bounds) = feature.bounds_nm() else {
        return members.iter().map(|m| m.name.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    };
    let mut names = BTreeSet::new();
    for member in members {
        if !boxes_within(f_bounds, member.bounds, ATTRIBUTION_GAP_NM) {
            continue;
        }
        if feature.material_gap_nm(&member.region).ok().flatten().is_some_and(|gap| gap <= ATTRIBUTION_GAP_NM) {
            names.insert(member.name.clone());
        }
    }
    if names.is_empty() {
        for member in members {
            if boxes_within(f_bounds, member.bounds, ATTRIBUTION_GAP_NM) {
                names.insert(member.name.clone());
            }
        }
    }
    names.into_iter().collect()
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
