//! Spread existing parallel tracks to a target edge-to-edge gap where the board has room.
//!
//! Two straight tracks on one layer face each other when they run in the same direction, a multiple
//! of 45 degrees, and overlap along it. The full plan opens each facing pair of different nets
//! closer than the target to the full target or leaves it as it is: both tracks move half of the
//! missing distance, or one of them moves all of it. A track in the way is pushed along when it may
//! move, so no facing gap ends up below both the target and its earlier value. A track moves
//! sideways only. At a corner with one other track of its net, that track is lengthened or
//! shortened on its own line to the new corner; the report lists it as reshaped.
//!
//! Every changed track is checked with the query that routing uses: copper and hole clearances
//! by net class, the board edge, and footprint rule areas that forbid tracks. It must keep every
//! contact it had and make no new one. The area it sweeps on the way must be clear of copper that
//! stays, holes, rule areas and the board edge too, so it never jumps over them. When a change
//! can reach a zone, the filled zones must join the same pads and vias as before. Finally the
//! design check must introduce no new findings beyond the baseline (checked on detached snapshots
//! across complete pages, per-kind counts and individual violations), which also covers parallel
//! run limits and matching groups. Changes that fail those last two checks are taken back, and
//! the rest is planned again.
//!
//! Locked, paired and length-constrained tracks (including standalone length-tuned meanders and
//! their routes, even with a spur at a bump base or a subdivided straight leg) stay fixed, and
//! pad, via and branch connections stay intact while the opposite end of a connected leg may
//! follow a reviewed corner. A preview
//! edits nothing and returns a `plan_token` binding the board, revision, target gap, scope and
//! proposed endpoints (including reshaped corner legs), plus below-target, newly facing and
//! changed directly facing gaps (using `null` for `old_gap_nm` or `proposed_gap_nm` when tracks do
//! not overlap in that state). Applying requires that `plan_token`, `selection` and the preview's
//! revision, rechecks the remaining changes together (refusing unsafe edits, shared-corner
//! omissions, partial split openings, moves depending on excluded tracks or mismatched
//! parameters/endpoints, while returning a no-op when no selected below-target opening remains)
//! and commits one undo step. Pair enumeration and report construction enforce the byte budget
//! incrementally so oversized boards refuse with `CapExceeded` before materializing quadratic rows.
use super::{
    bundle_route::places_across,
    straighten::{Accepted, Reserved, Skip, same_islands},
    *,
};
use crate::board::{
    clearance::{ClearanceQuery, Object, ObjectKind},
    drc::{Kind, Outline, Page, Report},
    fill::Fill,
    footprint_rule_area::Restriction,
    view::BoardTarget,
};
use crate::nets::ClassTarget;
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, io::Write, sync::Arc};

/// Preview or apply the spreading of existing parallel tracks to a target gap.
pub const SPREAD_TRACKS: &str = "pcb.spread_tracks";

/// Added to a zone's clearance when asking whether changed copper can change its fill, as
/// Widen Necked Tracks does.
const FILL_RESERVE_NM: i64 = 1_000;
/// Gaps closer than this are equal; it absorbs floating-point error only.
const EPSILON_NM: f64 = 1e-3;
/// Rounds over the open gaps. A gap that opens can free another, so rounds repeat until one opens none.
const MAX_ROUNDS: usize = 64;
/// Plans that a zone or design check may refuse, taking back the changes it names. After the last
/// one nothing moves.
const MAX_REPLANS: usize = 8;
/// Conservative lower bound on the compact JSON bytes of one `gaps` entry (three UUIDs, null nets,
/// null limit and keys is at least 227 bytes), used to refuse oversized boards before materializing
/// pairs, limits or JSON rows.
const MIN_GAP_ROW_BYTES: usize = 220;

/// Running byte budget that stops report construction before oversized JSON is allocated.
struct ReportBudget(usize);

impl ReportBudget {
    fn charge(&mut self, value: &Value) -> bool {
        serde_json::to_writer(&mut *self, value).is_ok()
    }
}

impl Write for ReportBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| std::io::Error::other("spread report byte limit exceeded"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Why a track may not move. The reason names are stable for command callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fixed {
    Locked,
    DifferentialPair,
    LengthMatched,
    /// Part of a standalone length-tuning meander or serpentine route whose length must stay intact.
    LengthTuned,
    /// The track's copper joins more than one net.
    ConflictingNets,
    /// The track does not run at a multiple of 45 degrees.
    UnsupportedAngle,
    /// The net needs a clearance larger than the target gap.
    TargetBelowClearance,
    /// A pad touches the track.
    ComponentConnection,
    ViaConnection,
    /// Another track or an arc joins it other than at a plain corner.
    BranchConnection,
    /// The track beside it at a corner can't follow: it is locked, tuned, runs at an unsupported
    /// angle, or continues in the same line.
    HeldCorner,
    /// The request does not address the track.
    NotAddressed,
}

impl Fixed {
    /// The stable reason in the report.
    const fn reason(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::DifferentialPair => "differential_pair",
            Self::LengthMatched => "length_matched",
            Self::LengthTuned => "length_tuned",
            Self::ConflictingNets => "conflicting_nets",
            Self::UnsupportedAngle => "unsupported_angle",
            Self::TargetBelowClearance => "target_below_clearance",
            Self::ComponentConnection => "component_connection",
            Self::ViaConnection => "via_connection",
            Self::BranchConnection => "branch_connection",
            Self::HeldCorner => "held_corner",
            Self::NotAddressed => "not_addressed",
        }
    }
}

/// What keeps a gap below the target.
#[derive(Clone, Debug)]
enum Limit {
    /// A track that would have to move may not.
    FixedTrack {
        track: Uuid,
        reason: Fixed,
    },
    Clearance {
        object: String,
        kind: &'static str,
        net: Option<String>,
        gap_nm: i64,
        required_nm: i64,
    },
    NewContact {
        object: String,
        kind: &'static str,
    },
    LostContact {
        object: String,
        kind: &'static str,
    },
    RuleArea {
        area: String,
    },
    BoardEdge {
        required_nm: i64,
    },
    /// A track or the leg at its corner would vanish or turn around.
    NoCornerRoom {
        track: Uuid,
    },
    /// Another gap below the target would change without reaching it.
    OtherGap {
        track: Uuid,
    },
    ZoneConnectivity,
    /// The design check would introduce a new finding (or could not verify a truncated listing).
    DesignCheck {
        finding: Kind,
    },
    /// The track that would open the gap was left out of the selection.
    NotSelected,
}

impl Limit {
    /// The stable kind in the report.
    const fn kind(&self) -> &'static str {
        match self {
            Self::FixedTrack { .. } => "fixed_track",
            Self::Clearance { .. } => "clearance",
            Self::NewContact { .. } => "new_contact",
            Self::LostContact { .. } => "lost_contact",
            Self::RuleArea { .. } => "rule_area",
            Self::BoardEdge { .. } => "board_edge",
            Self::NoCornerRoom { .. } => "no_corner_room",
            Self::OtherGap { .. } => "other_gap",
            Self::ZoneConnectivity => "zone_connectivity",
            Self::DesignCheck { .. } => "design_check",
            Self::NotSelected => "not_selected",
        }
    }

    fn value(&self) -> Value {
        let mut value = match self {
            Self::FixedTrack { track, reason } => json!({"track": track, "reason": reason.reason()}),
            Self::Clearance { object, kind, net, gap_nm, required_nm } => {
                json!({"object": object, "object_kind": kind, "net": net, "gap_nm": gap_nm, "required_nm": required_nm})
            }
            Self::NewContact { object, kind } | Self::LostContact { object, kind } => json!({"object": object, "object_kind": kind}),
            Self::RuleArea { area } => json!({"area": area}),
            Self::BoardEdge { required_nm } => json!({"required_nm": required_nm}),
            Self::NoCornerRoom { track } | Self::OtherGap { track } => json!({"track": track}),
            Self::DesignCheck { finding } => json!({"finding": finding}),
            Self::ZoneConnectivity | Self::NotSelected => json!({}),
        };
        value["kind"] = json!(self.kind());
        value
    }
}

fn object_kind(object: &Object) -> &'static str {
    if object.mechanical {
        return "hole";
    }
    match object.kind {
        ObjectKind::Pad => "pad",
        ObjectKind::Track => "track",
        ObjectKind::Via => "via",
        ObjectKind::Other => "other",
    }
}

/// A direction at a multiple of 45 degrees, the same for both ways along a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Dir {
    x: i64,
    y: i64,
}

impl Dir {
    fn of(track: &Track) -> Option<Self> {
        let (dx, dy) = (track.end.x_nm - track.start.x_nm, track.end.y_nm - track.start.y_nm);
        if (dx, dy) == (0, 0) || (dx != 0 && dy != 0 && dx.abs() != dy.abs()) {
            return None;
        }
        let sign = if dx < 0 || (dx == 0 && dy < 0) { -1 } else { 1 };
        Some(Self { x: sign * dx.signum(), y: sign * dy.signum() })
    }

    /// The distance one step along the normal moves a track.
    fn step_nm(self) -> f64 {
        ((self.x * self.x + self.y * self.y) as f64).sqrt()
    }

    fn unit(self) -> (f64, f64) {
        (self.x as f64 / self.step_nm(), self.y as f64 / self.step_nm())
    }

    /// `at` moved by whole steps along the left normal, the one [`places_across`] measures along.
    fn beside(self, at: Point, steps: i64) -> Option<Point> {
        let x_nm = i64::try_from(i128::from(at.x_nm) + i128::from(self.y) * i128::from(steps)).ok()?;
        let y_nm = i64::try_from(i128::from(at.y_nm) - i128::from(self.x) * i128::from(steps)).ok()?;
        let point = Point { x_nm, y_nm };
        crate::wire::valid_point(&point).then_some(point)
    }

    fn along(self, at: Point) -> i64 {
        at.x_nm * self.x + at.y_nm * self.y
    }
}

/// Where the lines through `p` along `d` and through `q` along `e` cross, when that is a bounded
/// whole-nanometre point. Whole normal steps keep it one for lines that crossed at one.
fn crossing(p: Point, d: Dir, q: Point, e: Dir) -> Option<Point> {
    let det = i128::from(d.x) * i128::from(e.y) - i128::from(d.y) * i128::from(e.x);
    if det == 0 {
        return None;
    }
    let along = (i128::from(q.x_nm) - i128::from(p.x_nm)) * i128::from(e.y) - (i128::from(q.y_nm) - i128::from(p.y_nm)) * i128::from(e.x);
    if along % det != 0 {
        return None;
    }
    let t = along / det;
    let x_nm = i64::try_from(i128::from(p.x_nm) + t * i128::from(d.x)).ok()?;
    let y_nm = i64::try_from(i128::from(p.y_nm) + t * i128::from(d.y)).ok()?;
    let point = Point { x_nm, y_nm };
    crate::wire::valid_point(&point).then_some(point)
}

/// The rounded convex hull of a track's linear motion from `from` to `to`.
fn swept_hull(from: Ends, to: Ends, radius: f64) -> PadContour {
    let mut points = [from[0], from[1], to[0], to[1]];
    points.sort_unstable_by_key(|p| (p.x_nm, p.y_nm));
    let mut core = Vec::with_capacity(6);
    let turn = |a: Point, b: Point, c: Point| {
        i128::from(b.x_nm - a.x_nm) * i128::from(c.y_nm - a.y_nm) - i128::from(b.y_nm - a.y_nm) * i128::from(c.x_nm - a.x_nm)
    };
    for reverse in [false, true] {
        let lower = core.len();
        for j in 0..points.len() {
            let p = points[if reverse { points.len() - 1 - j } else { j }];
            while core.len() >= lower + 2 && turn(core[core.len() - 2], core[core.len() - 1], p) <= 0 {
                core.pop();
            }
            core.push(p);
        }
        core.pop();
    }
    match core.as_slice() {
        [a, b, c, d] => {
            let mut contour = PadContour::quadrilateral([*a, *b, *c, *d]);
            contour.radius = radius;
            contour
        }
        [a, b, c] => {
            let mut contour = PadContour::quadrilateral([*a, *b, *c, *c]);
            contour.radius = radius;
            contour
        }
        _ => PadContour::capsule(points[0], points[3], radius),
    }
}

/// Which tracks a request addresses.
enum Scope {
    Board,
    Tracks(BTreeSet<Uuid>),
    /// Every accepted net of the target; see [`Accepted`].
    Nets {
        target: ClassTarget,
        memberships: Vec<usize>,
    },
}

impl Scope {
    fn new(project: &Project, view: BoardView<'_>, accepted: &Accepted, params: &Value) -> Result<Self, CommandError> {
        match (params.get("tracks"), params.get("target")) {
            (None, None) => Ok(Self::Board),
            (Some(_), None) => Ok(Self::Tracks(named(view, params, "tracks")?)),
            (None, Some(target)) => {
                let parsed = ClassTarget::parse(target)?;
                let resolved = crate::board::power::resolve_net_membership(project, view, &parsed);
                let mut memberships = match &parsed {
                    ClassTarget::Persistent { project: owner, scope, net } if *owner == project.id && *scope == project.net_scope() => {
                        let accepted = accepted.of(project, view, *net);
                        if accepted.is_empty() { vec![resolved?.0] } else { accepted }
                    }
                    _ => vec![resolved?.0],
                };
                memberships.sort_unstable();
                memberships.dedup();
                Ok(Self::Nets { target: parsed, memberships })
            }
            (Some(_), Some(_)) => Err(CommandError::InvalidParams("give tracks or target, not both".into())),
        }
    }

    fn includes(&self, id: Uuid, object: &Object) -> bool {
        match self {
            Self::Board => true,
            Self::Tracks(listed) => listed.contains(&id),
            Self::Nets { memberships, .. } => object.intended_nets.iter().any(|net| memberships.contains(net)),
        }
    }

    fn digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        match self {
            Self::Board => hasher.update([0u8]),
            Self::Tracks(listed) => {
                hasher.update([1u8]);
                hasher.update((listed.len() as u64).to_le_bytes());
                for id in listed {
                    hasher.update(id.as_bytes());
                }
            }
            Self::Nets { target, memberships } => {
                hasher.update([2u8]);
                let canonical = serde_json::to_string(target).unwrap_or_default();
                hasher.update((canonical.len() as u64).to_le_bytes());
                hasher.update(canonical.as_bytes());
                hasher.update((memberships.len() as u64).to_le_bytes());
                for &m in memberships {
                    hasher.update((m as u64).to_le_bytes());
                }
            }
        }
        hasher.finalize().into()
    }
}

/// The non-empty list of existing tracks in the parameter `name`.
fn named(view: BoardView<'_>, params: &Value, name: &str) -> Result<BTreeSet<Uuid>, CommandError> {
    let listed = ids(params, name, |id| view.tracks().binary_search_by_key(id, |track| track.id).is_ok())?;
    if listed.is_empty() {
        return Err(CommandError::InvalidParams(format!("{name} must name at least one track")));
    }
    Ok(listed)
}

/// Tracks by their position in the board's sorted list.
type Ends = [Point; 2];
/// Normal steps of each moved track.
type Shifts = BTreeMap<usize, i64>;
/// The new ends of every moved or reshaped track.
type Placed = BTreeMap<usize, Ends>;

/// One arrangement of the board's tracks.
#[derive(Clone, Default)]
struct Layout {
    shifts: Shifts,
    placed: Placed,
}

impl Layout {
    fn steps(&self, track: usize) -> i64 {
        self.shifts.get(&track).copied().unwrap_or(0)
    }
}

/// A facing pair below the target; the second track lies to the left of the first.
#[derive(Clone, Copy, Debug)]
struct Tight {
    pair: [usize; 2],
    gap_nm: f64,
}

/// The captured board and what may move on it.
struct Scene<'a> {
    project: &'a Project,
    view: BoardView<'a>,
    target: BoardTarget,
    query: &'a ClearanceQuery,
    outline: Outline,
    target_gap_nm: i64,
    report_max_bytes: usize,
    scope_digest: [u8; 32],
    tracks: &'a [Track],
    /// Each track's object in `query`.
    objects: Vec<usize>,
    dirs: Vec<Option<Dir>>,
    addressed: Vec<bool>,
    /// Tracks belonging to a standalone length-tuning meander/serpentine or its connected route.
    tuned: Vec<bool>,
    /// Why a track may not move; `None` for one that may.
    fixed: Vec<Option<Fixed>>,
    /// The other track at an end that is a plain corner, by track and end (0 start, 1 end).
    corners: BTreeMap<(usize, usize), usize>,
    /// Tracks on one layer in one direction, and how far each lies across it.
    groups: BTreeMap<(Uuid, Dir), Vec<usize>>,
    across: Vec<f64>,
    widest_nm: i64,
}

impl<'a> Scene<'a> {
    fn new(
        project: &'a Project,
        view: BoardView<'a>,
        target: BoardTarget,
        query: &'a ClearanceQuery,
        params: &Value,
        report_max_bytes: usize,
    ) -> Result<Self, CommandError> {
        let target_gap_nm: i64 = param(params, "gap_nm")?;
        let accepted = Accepted::new(project)?;
        let scope = Scope::new(project, view, &accepted, params)?;
        let scope_digest = scope.digest();
        let reserved = Reserved::new(project, view, query, &accepted)?;
        let tracks = view.tracks();
        let named: BTreeMap<&str, usize> = query
            .objects()
            .iter()
            .enumerate()
            .filter(|(_, object)| object.kind == ObjectKind::Track)
            .map(|(index, object)| (object.name.as_str(), index))
            .collect();
        let objects = tracks
            .iter()
            .map(|track| named.get(track.id.to_string().as_str()).copied())
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| CommandError::Unavailable("a track has no copper to check".into()))?;
        let dirs: Vec<_> = tracks.iter().map(Dir::of).collect();
        let mut groups: BTreeMap<(Uuid, Dir), Vec<usize>> = BTreeMap::new();
        for (at, track) in tracks.iter().enumerate() {
            if let Some(dir) = dirs[at] {
                groups.entry((track.layer, dir)).or_default().push(at);
            }
        }
        let mut across = vec![0.; tracks.len()];
        for ((_, dir), members) in &groups {
            let starts: Vec<Point> = members.iter().map(|&at| tracks[at].start).collect();
            for (&at, place) in members.iter().zip(places_across(&starts, dir.unit())) {
                across[at] = place;
            }
        }
        let addressed = tracks.iter().zip(&objects).map(|(track, &object)| scope.includes(track.id, &query.objects()[object])).collect();
        let widest_nm = tracks.iter().map(|track| track.width_nm).max().unwrap_or(0);
        let mut scene = Self {
            project,
            view,
            target,
            query,
            outline: view.outline_edges(),
            target_gap_nm,
            report_max_bytes,
            scope_digest,
            tracks,
            objects,
            dirs,
            addressed,
            tuned: Vec::new(),
            fixed: Vec::new(),
            corners: BTreeMap::new(),
            groups,
            across,
            widest_nm,
        };
        scene.tuned = scene.detect_tuning_structures();
        let by_object: BTreeMap<usize, usize> = scene.objects.iter().enumerate().map(|(track, &object)| (object, track)).collect();
        for at in 0..tracks.len() {
            let fixed = if scene.addressed[at] { scene.held(at, &reserved, &by_object)? } else { Some(Fixed::NotAddressed) };
            scene.fixed.push(fixed);
        }
        Ok(scene)
    }

    fn max_gap_rows(&self) -> usize {
        self.report_max_bytes / MIN_GAP_ROW_BYTES
    }

    fn cap_exceeded(&self) -> CommandError {
        CommandError::CapExceeded(format!("the report would exceed {} bytes; spread fewer tracks at a time", self.report_max_bytes))
    }

    /// Detect standalone length-tuning structures (meander bumps returning to a collinear baseline,
    /// such as those created by `pcb.tune_track_length`, and multi-bend serpentines) and protect
    /// every track on the same connected copper island (and same single net, when assigned) so
    /// spreading never alters a tuned route's length.
    fn detect_tuning_structures(&self) -> Vec<bool> {
        let count = self.tracks.len();
        if count < 5 {
            return vec![false; count];
        }
        let mut endpoints: BTreeMap<(Uuid, i64, i64), Vec<(usize, usize)>> = BTreeMap::new();
        for (at, track) in self.tracks.iter().enumerate() {
            endpoints.entry((track.layer, track.start.x_nm, track.start.y_nm)).or_default().push((at, 0));
            endpoints.entry((track.layer, track.end.x_nm, track.end.y_nm)).or_default().push((at, 1));
        }
        // Degree-2 internal joints connecting two straight segments of the same layer, width and
        // intended net set.
        let mut link: Vec<[Option<(usize, usize)>; 2]> = vec![[None; 2]; count];
        for list in endpoints.values() {
            if let [(a, ea), (b, eb)] = *list.as_slice()
                && a != b
                && self.tracks[a].width_nm == self.tracks[b].width_nm
                && self.object(a).intended_nets == self.object(b).intended_nets
            {
                link[a][ea] = Some((b, eb));
                link[b][eb] = Some((a, ea));
            }
        }
        let incident_at = |point: Point, exclude: usize, layer: Uuid, width_nm: i64, nets: &[usize], into: bool| -> Vec<(usize, Point, Point)> {
            endpoints
                .get(&(layer, point.x_nm, point.y_nm))
                .into_iter()
                .flatten()
                .filter_map(|&(other, end)| {
                    if other == exclude || self.tracks[other].width_nm != width_nm || self.object(other).intended_nets != nets {
                        return None;
                    }
                    let far = if end == 0 { self.tracks[other].end } else { self.tracks[other].start };
                    Some(if into { (other, far, point) } else { (other, point, far) })
                })
                .collect()
        };
        let walk_chain = |start: usize, start_end: usize, visited: &mut [bool], seeded: &mut [bool]| {
            let mut segs: Vec<(usize, Point, Point)> = Vec::new();
            let mut cur = start;
            let mut entry_end = start_end;
            let mut last_exit_end = 1 - start_end;
            while !visited[cur] {
                visited[cur] = true;
                let exit_end = 1 - entry_end;
                last_exit_end = exit_end;
                let track = &self.tracks[cur];
                let (p0, p1) = if entry_end == 0 { (track.start, track.end) } else { (track.end, track.start) };
                segs.push((cur, p0, p1));
                let Some((next, next_entry)) = link[cur][exit_end] else { break };
                cur = next;
                entry_end = next_entry;
            }
            if segs.len() < 3 {
                return;
            }
            let closed = link[start][start_end].is_some();
            let first = &self.tracks[segs[0].0];
            let first_nets = &self.object(segs[0].0).intended_nets;
            let entry_candidates =
                if !closed { incident_at(segs[0].1, segs[0].0, first.layer, first.width_nm, first_nets, true) } else { Vec::new() };
            let last_idx = segs[segs.len() - 1].0;
            let exit_candidates = if link[last_idx][last_exit_end].is_none() {
                incident_at(segs[segs.len() - 1].2, last_idx, first.layer, first.width_nm, first_nets, false)
            } else {
                Vec::new()
            };
            let legs = coalesce_chain(&segs, closed);
            mark_tuned_chain(&legs, &entry_candidates, &exit_candidates, seeded);
        };
        let mut visited = vec![false; count];
        let mut seeded = vec![false; count];
        // Walk open chains from their degree-1 / branch / pad ends first.
        for at in 0..count {
            if visited[at] {
                continue;
            }
            match link[at] {
                [None, Some(_)] => walk_chain(at, 0, &mut visited, &mut seeded),
                [Some(_), None] => walk_chain(at, 1, &mut visited, &mut seeded),
                _ => {}
            }
        }
        // Walk any remaining closed loops.
        for at in 0..count {
            if !visited[at] && link[at][0].is_some() && link[at][1].is_some() {
                walk_chain(at, 0, &mut visited, &mut seeded);
            }
        }
        let mut tuned_islands = BTreeSet::new();
        let mut tuned_nets = BTreeSet::new();
        for (at, &hit) in seeded.iter().enumerate() {
            if hit {
                let obj = self.object(at);
                tuned_islands.insert(obj.island);
                if obj.intended_nets.len() == 1 {
                    tuned_nets.insert(obj.intended_nets[0]);
                }
            }
        }
        if tuned_islands.is_empty() && tuned_nets.is_empty() {
            return seeded;
        }
        (0..count)
            .map(|at| {
                if seeded[at] {
                    return true;
                }
                let obj = self.object(at);
                tuned_islands.contains(&obj.island) || (obj.intended_nets.len() == 1 && tuned_nets.contains(&obj.intended_nets[0]))
            })
            .collect()
    }

    /// Why the track may not move, noting its corners when it may.
    fn held(&mut self, at: usize, reserved: &Reserved, by_object: &BTreeMap<usize, usize>) -> Result<Option<Fixed>, CommandError> {
        let tracks = self.tracks;
        let (track, object) = (&tracks[at], self.object(at));
        if track.locked {
            return Ok(Some(Fixed::Locked));
        }
        if object.intended_nets.len() > 1 {
            return Ok(Some(Fixed::ConflictingNets));
        }
        match reserved.skip(object) {
            Some(Skip::DifferentialPair) => return Ok(Some(Fixed::DifferentialPair)),
            Some(_) => return Ok(Some(Fixed::LengthMatched)),
            None => {}
        }
        if self.tuned[at] {
            return Ok(Some(Fixed::LengthTuned));
        }
        let Some(dir) = self.dirs[at] else { return Ok(Some(Fixed::UnsupportedAngle)) };
        let rules = self.query.authority().rules().values;
        let own = self.query.probe_policy(&object.intended_nets)?.map_or(rules, |applied| applied.hard_values(rules));
        if self.target_gap_nm < own.clearance_nm {
            return Ok(Some(Fixed::TargetBelowClearance));
        }
        let mut held = None;
        let mut corners: [Option<usize>; 2] = [None; 2];
        for contact in self.contacts(at)? {
            let other = &self.query.objects()[contact];
            let shared = by_object.get(&contact).and_then(|&other| {
                let shares = |end: Point| [self.tracks[other].start, self.tracks[other].end].contains(&end);
                match [shares(track.start), shares(track.end)] {
                    [true, false] => Some((other, 0)),
                    [false, true] => Some((other, 1)),
                    _ => None,
                }
            });
            let reason = match (other.kind, shared) {
                (ObjectKind::Pad, _) => Fixed::ComponentConnection,
                (ObjectKind::Via, _) => Fixed::ViaConnection,
                (_, Some((other, end))) if corners[end].is_none() => {
                    let follows = !self.tracks[other].locked
                        && !self.tuned[other]
                        && self.dirs[other].is_some_and(|leg| leg != dir)
                        && self.object(other).intended_nets == object.intended_nets;
                    if follows {
                        corners[end] = Some(other);
                        continue;
                    }
                    Fixed::HeldCorner
                }
                _ => Fixed::BranchConnection,
            };
            held = Some(held.map_or(reason, |held: Fixed| held.min(reason)));
        }
        if held.is_none() {
            for (end, other) in corners.into_iter().enumerate().filter_map(|(end, other)| Some((end, other?))) {
                let corner = [track.start, track.end][end];
                let far = usize::from(self.tracks[other].start != corner);
                self.corners.insert((at, end), other);
                self.corners.insert((other, far), at);
            }
        }
        Ok(held)
    }

    fn object(&self, track: usize) -> &Object {
        &self.query.objects()[self.objects[track]]
    }

    /// The objects that touch a track as it is on the board.
    fn contacts(&self, track: usize) -> Result<BTreeSet<usize>, CommandError> {
        let (own, index) = (self.object(track), self.objects[track]);
        let near = self.query.candidates_within(&own.contour, &[self.tracks[track].layer], 0.)?;
        Ok(near.into_iter().filter(|&other| other != index && self.query.objects()[other].contour.gap(&own.contour) <= 0.).collect())
    }

    fn ends(&self, layout: &Layout, track: usize) -> Ends {
        layout.placed.get(&track).copied().unwrap_or([self.tracks[track].start, self.tracks[track].end])
    }

    fn contour(&self, track: usize, [start, end]: Ends) -> PadContour {
        PadContour::capsule(start, end, self.tracks[track].width_nm as f64 / 2.)
    }

    /// Whether both tracks belong to one known net, so no spacing rule applies between them.
    fn same_net(&self, a: usize, b: usize) -> bool {
        let (a, b) = (&self.object(a).intended_nets, &self.object(b).intended_nets);
        a.len() == 1 && a == b
    }

    /// The distance a step moves this track; only called for tracks with a direction.
    fn step_nm(&self, track: usize) -> f64 {
        self.dirs[track].map_or(1., Dir::step_nm)
    }

    fn place(&self, layout: &Layout, track: usize) -> f64 {
        self.across[track] + layout.steps(track) as f64 * self.step_nm(track)
    }

    /// The edge gap across two parallel tracks.
    fn gap(&self, layout: &Layout, a: usize, b: usize) -> f64 {
        (self.place(layout, a) - self.place(layout, b)).abs() - (self.tracks[a].width_nm + self.tracks[b].width_nm) as f64 / 2.
    }

    /// The longitudinal overlap interval of two parallel tracks in `state`, if positive.
    fn overlaps_in(&self, state: &Layout, a: usize, b: usize) -> Option<(i64, i64)> {
        let dir = self.dirs[a]?;
        let span = |ends: Ends| {
            let [p0, p1] = ends.map(|end| dir.along(end));
            (p0.min(p1), p0.max(p1))
        };
        let (a0, a1) = span(self.ends(state, a));
        let (b0, b1) = span(self.ends(state, b));
        let (lo, hi) = (a0.max(b0), a1.min(b1));
        (lo < hi).then_some((lo, hi))
    }

    /// Whether two parallel tracks of different nets overlap along their direction in `layout`.
    fn faces(&self, layout: &Layout, a: usize, b: usize) -> bool {
        !self.same_net(a, b) && self.overlaps_in(layout, a, b).is_some()
    }

    /// Every direction group in order across it.
    fn rows(&self, layout: &Layout) -> BTreeMap<(Uuid, Dir), Vec<usize>> {
        let mut rows = self.groups.clone();
        for row in rows.values_mut() {
            self.sort(layout, row);
        }
        rows
    }

    fn sort(&self, layout: &Layout, row: &mut [usize]) {
        row.sort_by(|&a, &b| self.place(layout, a).total_cmp(&self.place(layout, b)).then(a.cmp(&b)));
    }

    /// The facing tracks within `reach_nm` of a track's edge on one side (1 left, -1 right).
    fn neighbours<'b>(&'b self, layout: &'b Layout, row: &'b [usize], track: usize, side: i64, reach_nm: f64) -> impl Iterator<Item = usize> + 'b {
        let from = self.place(layout, track);
        let within = reach_nm + (self.tracks[track].width_nm + self.widest_nm) as f64 / 2.;
        let (low, high) = if side > 0 { (from, from + within) } else { (from - within, from) };
        let first = row.partition_point(|&other| self.place(layout, other) < low);
        row[first..].iter().copied().take_while(move |&other| self.place(layout, other) <= high).filter(move |&other| {
            other != track
                && (self.place(layout, other) - from) * side as f64 > 0.
                && self.gap(layout, track, other) <= reach_nm
                && self.faces(layout, track, other)
        })
    }

    /// The facing pairs below the target with at least one addressed track, in a stable order.
    /// Enforces `max_gap_rows` incrementally so dense boards return `CapExceeded` before
    /// materializing quadratic candidates.
    fn tight(&self, layout: &Layout, rows: &BTreeMap<(Uuid, Dir), Vec<usize>>) -> Result<Vec<Tight>, CommandError> {
        let target = self.target_gap_nm as f64;
        let max_rows = self.max_gap_rows();
        let mut found = Vec::new();
        for row in rows.values() {
            for &a in row {
                for b in self.neighbours(layout, row, a, 1, target) {
                    let gap_nm = self.gap(layout, a, b);
                    if gap_nm < target - EPSILON_NM && (self.addressed[a] || self.addressed[b]) {
                        if found.len() >= max_rows {
                            return Err(self.cap_exceeded());
                        }
                        found.push(Tight { pair: [a, b], gap_nm });
                    }
                }
            }
        }
        Ok(found)
    }

    /// Every track of a different net in `row` on `side` (`1` left, `-1` right) that directly
    /// faces `track` in `state` along at least part of `track`'s longitudinal span (not completely
    /// occluded by intervening tracks), regardless of distance.
    fn directly_facing_neighbours(&self, state: &Layout, row: &[usize], track: usize, side: i64) -> Vec<usize> {
        let Some(dir) = self.dirs[track] else { return Vec::new() };
        let span = |at: usize| {
            let [p0, p1] = self.ends(state, at).map(|end| dir.along(end));
            (p0.min(p1), p0.max(p1))
        };
        let from = self.place(state, track);
        let (t0, t1) = span(track);
        if t0 >= t1 {
            return Vec::new();
        }
        let mut uncovered: Vec<(i64, i64)> = vec![(t0, t1)];
        let mut pending: Vec<(i64, i64)> = Vec::new();
        let mut pending_place: Option<f64> = None;
        let mut visible = Vec::new();

        let subtract = |intervals: &mut Vec<(i64, i64)>, (cl, ch): (i64, i64)| {
            let mut next = Vec::with_capacity(intervals.len());
            for &(lo, hi) in intervals.iter() {
                if ch <= lo || cl >= hi {
                    next.push((lo, hi));
                } else {
                    if lo < cl {
                        next.push((lo, cl));
                    }
                    if ch < hi {
                        next.push((ch, hi));
                    }
                }
            }
            *intervals = next;
        };

        let flush = |uncovered: &mut Vec<(i64, i64)>, pending: &mut Vec<(i64, i64)>| {
            for cut in pending.drain(..) {
                subtract(uncovered, cut);
                if uncovered.is_empty() {
                    break;
                }
            }
        };

        let start_idx = if side > 0 {
            row.partition_point(|&other| self.place(state, other) <= from + EPSILON_NM)
        } else {
            row.partition_point(|&other| self.place(state, other) < from - EPSILON_NM)
        };

        let mut inspect = |other: usize| -> bool {
            if other == track {
                return true;
            }
            let p = self.place(state, other);
            if let Some(prev) = pending_place
                && (p - prev).abs() > EPSILON_NM
            {
                flush(&mut uncovered, &mut pending);
                pending_place = None;
                if uncovered.is_empty() {
                    return false;
                }
            }
            let (o0, o1) = span(other);
            let (lo, hi) = (o0.max(t0), o1.min(t1));
            if lo < hi && uncovered.iter().any(|&(u0, u1)| lo < u1 && hi > u0) {
                if !self.same_net(track, other) {
                    visible.push(other);
                }
                pending.push((lo, hi));
                if pending_place.is_none() {
                    pending_place = Some(p);
                }
            }
            true
        };

        if side > 0 {
            for &other in &row[start_idx..] {
                if !inspect(other) {
                    break;
                }
            }
        } else {
            for &other in row[..start_idx].iter().rev() {
                if !inspect(other) {
                    break;
                }
            }
        }
        visible
    }

    /// Originally tight and final tight facing pairs touching an addressed track, plus directly
    /// facing pairs involving any moved or reshaped track whose spacing or facing overlap changed
    /// (regardless of target distance), capped early by `max_gap_rows`.
    fn reported_gaps(&self, layout: &Layout) -> Result<Vec<[usize; 2]>, CommandError> {
        let original = Layout::default();
        let orig_rows = self.rows(&original);
        let new_rows = self.rows(layout);
        let max_rows = self.max_gap_rows();
        let mut pairs: BTreeSet<[usize; 2]> = BTreeSet::new();
        let canonical = |a: usize, b: usize| {
            if self.place(&original, a).total_cmp(&self.place(&original, b)).then(a.cmp(&b)).is_le() { [a, b] } else { [b, a] }
        };
        let mut record = |pair: [usize; 2]| -> Result<(), CommandError> {
            if !pairs.contains(&pair) {
                if pairs.len() >= max_rows {
                    return Err(self.cap_exceeded());
                }
                pairs.insert(pair);
            }
            Ok(())
        };
        for tight in self.tight(&original, &orig_rows)? {
            record(canonical(tight.pair[0], tight.pair[1]))?;
        }
        for tight in self.tight(layout, &new_rows)? {
            record(canonical(tight.pair[0], tight.pair[1]))?;
        }
        for &track in layout.placed.keys() {
            let Some(dir) = self.dirs[track] else { continue };
            let key = (self.tracks[track].layer, dir);
            for (state, row) in [(&original, &orig_rows[&key]), (layout, &new_rows[&key])] {
                for side in [-1, 1] {
                    for other in self.directly_facing_neighbours(state, row, track, side) {
                        let faced_before = self.overlaps_in(&original, track, other).is_some();
                        let faced_after = self.overlaps_in(layout, track, other).is_some();
                        let gap_changed =
                            faced_before && faced_after && (self.gap(layout, track, other) - self.gap(&original, track, other)).abs() > EPSILON_NM;
                        if faced_before != faced_after || gap_changed {
                            record(canonical(track, other))?;
                        }
                    }
                }
            }
        }
        let mut ordered: Vec<[usize; 2]> = pairs.into_iter().collect();
        ordered.sort_by(|&[a1, b1], &[a2, b2]| {
            (self.tracks[a1].layer, self.dirs[a1])
                .cmp(&(self.tracks[a2].layer, self.dirs[a2]))
                .then_with(|| self.place(&original, a1).total_cmp(&self.place(&original, a2)))
                .then(a1.cmp(&a2))
                .then_with(|| self.place(&original, b1).total_cmp(&self.place(&original, b2)))
                .then(b1.cmp(&b2))
        });
        Ok(ordered)
    }

    /// Deterministic SHA-256 token binding the board, revision, target gap, scope, addressed tracks
    /// and every proposed track edit (moved and reshaped endpoints) in `layout`.
    fn plan_token(&self, revision: u64, layout: &Layout) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"pcb.spread_tracks.v1\0");
        hasher.update(self.target.board.as_bytes());
        hasher.update(revision.to_le_bytes());
        hasher.update(self.target_gap_nm.to_le_bytes());
        hasher.update(self.scope_digest);
        let addressed_count = self.addressed.iter().filter(|&&yes| yes).count() as u64;
        hasher.update(addressed_count.to_le_bytes());
        for (at, &yes) in self.addressed.iter().enumerate() {
            if yes {
                hasher.update(self.tracks[at].id.as_bytes());
            }
        }
        hasher.update((layout.placed.len() as u64).to_le_bytes());
        for (&at, &[start, end]) in &layout.placed {
            let track = &self.tracks[at];
            hasher.update(track.id.as_bytes());
            hasher.update(layout.steps(at).to_le_bytes());
            for pt in [track.start, track.end, start, end] {
                hasher.update(pt.x_nm.to_le_bytes());
                hasher.update(pt.y_nm.to_le_bytes());
            }
        }
        format!("{:x}", hasher.finalize())
    }

    /// The moves that open `tight` by the given steps to its right and left, with every track they push.
    fn push(&self, layout: &Layout, row: &[usize], tight: Tight, steps: [i64; 2], frozen: &BTreeMap<usize, Limit>) -> Result<Shifts, Limit> {
        let target = self.target_gap_nm as f64;
        let [right, left] = tight.pair;
        let mut moves = Shifts::new();
        let mut queue = VecDeque::new();
        for (track, steps) in [(right, -steps[0]), (left, steps[1])] {
            if steps != 0 {
                moves.insert(track, steps);
                queue.push_back(track);
            }
        }
        while let Some(track) = queue.pop_front() {
            if let Some(reason) = self.fixed[track] {
                return Err(Limit::FixedTrack { track: self.tracks[track].id, reason });
            }
            if let Some(limit) = frozen.get(&track) {
                return Err(limit.clone());
            }
            let (own, step) = (moves[&track], self.step_nm(track));
            let side = own.signum();
            for other in self.neighbours(layout, row, track, side, target + own.abs() as f64 * step) {
                let theirs = moves.get(&other).copied().unwrap_or(0);
                if theirs * side < 0 {
                    return Err(Limit::OtherGap { track: self.tracks[other].id });
                }
                let gap = self.gap(layout, track, other);
                let missing = gap.min(target) - (gap + ((theirs - own) * side) as f64 * step);
                if missing > EPSILON_NM {
                    moves.insert(other, theirs + side * ((missing - EPSILON_NM) / step).ceil() as i64);
                    queue.push_back(other);
                }
            }
        }
        // A gap this does not open to the target stays as it is.
        for (&track, &own) in &moves {
            let step = self.step_nm(track);
            for side in [-1, 1] {
                for other in self.neighbours(layout, row, track, side, target) {
                    let gap = self.gap(layout, track, other);
                    let after = gap + ((moves.get(&other).copied().unwrap_or(0) - own) * side) as f64 * step;
                    if gap < target - EPSILON_NM && after < target - EPSILON_NM && (after - gap).abs() > EPSILON_NM {
                        return Err(Limit::OtherGap { track: self.tracks[other].id });
                    }
                }
            }
        }
        Ok(moves)
    }

    /// The new ends of every moved track and of the legs at its corners.
    fn placed(&self, shifts: &Shifts) -> Result<Placed, Limit> {
        let steps = |track: usize| shifts.get(&track).copied().unwrap_or(0);
        let legs = shifts.keys().flat_map(|&track| [0, 1].into_iter().filter_map(move |end| self.corners.get(&(track, end)).copied()));
        let affected: BTreeSet<usize> = shifts.keys().copied().chain(legs).collect();
        let mut placed = Placed::new();
        for at in affected {
            let track = &self.tracks[at];
            let refused = || Limit::NoCornerRoom { track: track.id };
            let dir = self.dirs[at].ok_or_else(refused)?;
            let mut ends = [track.start, track.end];
            for (end, point) in ends.iter_mut().enumerate() {
                let beside = dir.beside(*point, steps(at)).ok_or_else(refused)?;
                *point = match self.corners.get(&(at, end)) {
                    Some(&other) if steps(at) != 0 || steps(other) != 0 => {
                        let leg = self.dirs[other].ok_or_else(refused)?;
                        let other_beside = leg.beside(*point, steps(other)).ok_or_else(refused)?;
                        crossing(beside, dir, other_beside, leg).ok_or_else(refused)?
                    }
                    _ => beside,
                };
            }
            let length = |[start, end]: Ends| (dir.along(end) - dir.along(start)).signum();
            if length(ends) != length([track.start, track.end]) {
                return Err(refused());
            }
            placed.insert(at, ends);
        }
        Ok(placed)
    }

    /// The first rule that `changed` tracks would break in the arrangement `placed`, or on the way
    /// there from their places on the board. The way is checked against everything that stays;
    /// other changed tracks are checked at their new places only.
    fn blocked(&self, placed: &Placed, changed: impl Iterator<Item = usize>) -> Result<Option<Limit>, CommandError> {
        let objects = self.query.objects();
        let moved: BTreeMap<usize, usize> = placed.keys().map(|&track| (self.objects[track], track)).collect();
        for at in changed {
            let (own, layers) = (self.object(at), [self.tracks[at].layer]);
            let contour = self.contour(at, placed[&at]);
            if let Some(area) = self.query.authority().restricted_area(&contour, &layers, Restriction::Tracks, &own.intended_nets)? {
                return Ok(Some(Limit::RuleArea { area }));
            }
            let probe = self.query.probe_membership_excluding(&contour, &layers, &own.intended_nets, |index| moved.contains_key(&index))?;
            let rules = self.query.authority().rules().values;
            let required_nm = probe.probe_rules.as_ref().map_or(rules, |applied| applied.hard_values(rules)).edge_clearance_nm;
            if !self.outline.allows_copper(&contour, required_nm) {
                return Ok(Some(Limit::BoardEdge { required_nm }));
            }
            let original_contacts = self.contacts(at)?;
            let mut contacts = original_contacts.clone();
            // Every obstacle with its new gap, required gap, and whether the pair breaks a rule.
            let mut pairs: Vec<(usize, f64, i64, bool)> =
                probe.decisions.iter().map(|d| (d.second, d.gap_nm, d.clearance_nm, d.clearance_violation || d.conflicting_nets)).collect();
            for (&index, &other) in moved.iter().filter(|(_, other)| **other != at && self.tracks[**other].layer == layers[0]) {
                let gap = contour.gap(&self.contour(other, placed[&other]));
                let required = self.query.membership_clearance(&own.intended_nets, &objects[index].intended_nets);
                pairs.push((index, gap, required, !self.same_net(at, other) && (gap <= 0. || gap < required as f64)));
            }
            pairs.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
            for (index, gap, required_nm, broken) in pairs {
                let object = &objects[index];
                let (name, kind) = (|| object.name.clone(), object_kind(object));
                if gap <= 0. && contacts.remove(&index) {
                    continue;
                }
                // Copper that is already too close may not come closer.
                if broken && gap < own.contour.gap(&object.contour) - EPSILON_NM {
                    let gap_nm = gap.round() as i64;
                    return Ok(Some(Limit::Clearance { object: name(), kind, net: object.net.clone(), gap_nm, required_nm }));
                }
                if gap <= 0. {
                    return Ok(Some(Limit::NewContact { object: name(), kind }));
                }
            }
            if let Some(object) = contacts.first().map(|&index| &objects[index]) {
                return Ok(Some(Limit::LostContact { object: object.name.clone(), kind: object_kind(object) }));
            }
            let original = [self.tracks[at].start, self.tracks[at].end];
            if placed[&at] != original {
                let sweep = swept_hull(original, placed[&at], self.tracks[at].width_nm as f64 / 2.);
                if let Some(area) = self.query.authority().restricted_area(&sweep, &layers, Restriction::Tracks, &own.intended_nets)? {
                    return Ok(Some(Limit::RuleArea { area }));
                }
                if !self.outline.allows_copper(&sweep, required_nm) {
                    return Ok(Some(Limit::BoardEdge { required_nm }));
                }
                let sweep_probe = self.query.probe_membership_excluding(&sweep, &layers, &own.intended_nets, |index| moved.contains_key(&index))?;
                let mut swept: Vec<_> = sweep_probe.decisions.iter().collect();
                swept.sort_by(|a, b| a.gap_nm.total_cmp(&b.gap_nm).then(a.second.cmp(&b.second)));
                for d in swept {
                    if original_contacts.contains(&d.second) {
                        continue;
                    }
                    let object = &objects[d.second];
                    if (d.clearance_violation || d.conflicting_nets) && d.gap_nm < own.contour.gap(&object.contour) - EPSILON_NM {
                        return Ok(Some(Limit::Clearance {
                            object: object.name.clone(),
                            kind: object_kind(object),
                            net: object.net.clone(),
                            gap_nm: d.gap_nm.round() as i64,
                            required_nm: d.clearance_nm,
                        }));
                    }
                    if d.gap_nm <= 0. {
                        return Ok(Some(Limit::NewContact { object: object.name.clone(), kind: object_kind(object) }));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Open one gap to the target, or say why it stays.
    fn open(&self, layout: &Layout, row: &[usize], tight: Tight, frozen: &BTreeMap<usize, Limit>) -> Result<Result<Layout, Limit>, CommandError> {
        let missing = ((self.target_gap_nm as f64 - tight.gap_nm - EPSILON_NM) / self.step_nm(tight.pair[0])).ceil() as i64;
        let half = missing / 2;
        let mut kept: Option<Limit> = None;
        for steps in [[half, missing - half], [missing, 0], [0, missing]] {
            let limit = match self.push(layout, row, tight, steps, frozen) {
                Err(limit) => limit,
                Ok(moves) => {
                    let mut shifts = layout.shifts.clone();
                    for (track, steps) in moves {
                        *shifts.entry(track).or_insert(0) += steps;
                    }
                    shifts.retain(|_, steps| *steps != 0);
                    match self.placed(&shifts) {
                        Err(limit) => limit,
                        Ok(placed) => {
                            // A track that returns to its place on the board is checked there too.
                            let mut checked = placed.clone();
                            for &track in layout.placed.keys() {
                                checked.entry(track).or_insert([self.tracks[track].start, self.tracks[track].end]);
                            }
                            let changed: Vec<usize> =
                                checked.iter().filter(|(track, ends)| self.ends(layout, **track) != **ends).map(|(&track, _)| track).collect();
                            match self.blocked(&checked, changed.into_iter())? {
                                Some(limit) => limit,
                                None => return Ok(Ok(Layout { shifts, placed })),
                            }
                        }
                    }
                }
            };
            // What blocks the side that may move says more than that the other side may not.
            let own = |limit: &Limit| matches!(limit, Limit::FixedTrack { track, .. } if tight.pair.iter().any(|&at| self.tracks[at].id == *track));
            if kept.as_ref().is_none_or(|kept| own(kept) && !own(&limit)) {
                kept = Some(limit);
            }
        }
        Ok(Err(kept.unwrap_or(Limit::NotSelected)))
    }

    /// Open every gap that can be opened with the `frozen` tracks in place. Returns the
    /// arrangement and why each remaining gap stays.
    fn arrange(&self, frozen: &BTreeMap<usize, Limit>) -> Result<(Layout, BTreeMap<[usize; 2], Limit>), CommandError> {
        let mut layout = Layout::default();
        let mut limits = BTreeMap::new();
        for _ in 0..MAX_ROUNDS {
            let mut rows = self.rows(&layout);
            let mut opened = false;
            limits.clear();
            for Tight { pair, .. } in self.tight(&layout, &rows)? {
                // An earlier gap of this round may have opened this one too.
                let gap_nm = self.gap(&layout, pair[0], pair[1]);
                let Some(dir) = self.dirs[pair[0]].filter(|_| gap_nm < self.target_gap_nm as f64 - EPSILON_NM) else { continue };
                let Some(row) = rows.get_mut(&(self.tracks[pair[0]].layer, dir)) else { continue };
                match self.open(&layout, row, Tight { pair, gap_nm }, frozen)? {
                    Ok(next) => {
                        layout = next;
                        // Only tracks of this row move; legs at their corners keep their lines.
                        self.sort(&layout, row);
                        opened = true;
                    }
                    Err(limit) => {
                        limits.insert(pair, limit);
                    }
                }
            }
            if !opened {
                break;
            }
        }
        Ok((layout, limits))
    }

    /// The project with `placed` applied, checked as a saved board is.
    ///
    /// # Errors
    /// `InvalidParams` when the board validation refuses the tracks, and the lock check's error if a
    /// locked track would change.
    fn applied(&self, placed: &Placed) -> Result<Project, CommandError> {
        let ends: BTreeMap<Uuid, Ends> = placed.iter().map(|(&track, &ends)| (self.tracks[track].id, ends)).collect();
        let mut tracks = self.project.board.tracks.clone();
        for track in &mut tracks {
            if let Some(&[start, end]) = ends.get(&track.id) {
                (track.start, track.end) = (start, end);
            }
        }
        let mut vias = self.project.board.vias.clone();
        validate(self.project, &mut tracks, &mut vias).map_err(CommandError::InvalidParams)?;
        let mut next = self.project.clone();
        let board = Arc::make_mut(&mut next.board);
        board.tracks = tracks;
        board.vias = vias;
        protect_locked(self.project, &next)?;
        Ok(next)
    }

    /// The moved tracks behind a changed track: itself, or the ones at its corners.
    fn movers(&self, shifts: &Shifts, track: usize) -> Vec<usize> {
        let corners = [0, 1].into_iter().filter_map(|end| self.corners.get(&(track, end)).copied());
        std::iter::once(track).chain(corners).filter(|track| shifts.contains_key(track)).collect()
    }

    fn reaches_zone(&self, track: usize, ends: Ends) -> bool {
        let clearance_nm = self.query.authority().clearance_nm();
        let contour = self.contour(track, ends);
        self.view.zones().iter().filter(|zone| zone.layers.contains(&self.tracks[track].layer)).any(|zone| {
            let margin = (zone.options.clearance_nm.unwrap_or_default().max(clearance_nm) + FILL_RESERVE_NM) as f64;
            ends.iter().any(|&end| zone.contains(end))
                || std::iter::once(&zone.points)
                    .chain(&zone.holes)
                    .any(|ring| ring.iter().zip(ring.iter().cycle().skip(1)).any(|(a, b)| PadContour::capsule(*a, *b, 0.).gap(&contour) <= margin))
        })
    }

    /// What the whole board says against an arrangement, and the moved tracks to take back.
    fn board_limit(&self, layout: &Layout, before: &mut Option<Report>) -> Result<Option<(Limit, Vec<usize>)>, CommandError> {
        // Speculative checks run on detached snapshots so preview and refused applies never
        // mutate or evict the live session's fill, graphics, or via-contact caches.
        let next = self.applied(&layout.placed)?.routing_snapshot();
        let after = next.board_view(self.target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let original = Layout::default();
        let reaching: BTreeSet<usize> = layout
            .placed
            .iter()
            .filter(|(track, ends)| self.reaches_zone(**track, **ends) || self.reaches_zone(**track, self.ends(&original, **track)))
            .flat_map(|(&track, _)| self.movers(&layout.shifts, track))
            .collect();
        if !reaching.is_empty() {
            fn fill(view: BoardView<'_>) -> Option<Arc<Fill>> {
                crate::board::fill::compute_cancellable(view, None, &mut |_| {}).ok()
            }
            let current = match self.view.filled_zones() {
                Some(Ok(current)) => Some(current),
                _ => {
                    let baseline = self.project.routing_snapshot();
                    baseline.board_view(self.target).and_then(fill)
                }
            };
            if !current.zip(fill(after)).is_some_and(|(before, after)| same_islands(&before.copper, &after.copper)) {
                return Ok(Some((Limit::ZoneConnectivity, reaching.into_iter().collect())));
            }
        }
        let before = match before {
            Some(report) => report,
            None => {
                let baseline = self.project.routing_snapshot();
                let view = baseline.board_view(self.target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
                before.insert(view.check_design_with_connectivity(view.effective_rules(), Page::default()).0)
            }
        };
        let report = after.check_design_with_connectivity(after.effective_rules(), Page::default()).0;
        let Some((finding, items)) = drc_regression(before, &report) else { return Ok(None) };
        let mut named: BTreeSet<usize> = layout
            .placed
            .keys()
            .filter(|&&track| items.contains(&self.tracks[track].id.to_string()))
            .flat_map(|&track| self.movers(&layout.shifts, track))
            .collect();
        if named.is_empty() {
            named.extend(layout.shifts.keys());
        }
        Ok(Some((Limit::DesignCheck { finding }, named.into_iter().collect())))
    }

    /// Plan the whole request, then reduce it to `selection` when one is given.
    ///
    /// # Errors
    /// `InvalidParams` when `selection` names a track that does not move, or can't be applied alone.
    fn plan(&self, selection: Option<&BTreeSet<Uuid>>) -> Result<Plan, CommandError> {
        let mut frozen = BTreeMap::new();
        let mut before = None;
        let mut replans = 0;
        let (whole, mut limits) = loop {
            let (layout, limits) = self.arrange(&frozen)?;
            if layout.shifts.is_empty() {
                break (layout, limits);
            }
            let Some((limit, tracks)) = self.board_limit(&layout, &mut before)? else { break (layout, limits) };
            replans += 1;
            let tracks = if replans < MAX_REPLANS { tracks } else { (0..self.tracks.len()).collect() };
            frozen.extend(tracks.into_iter().map(|track| (track, limit.clone())));
        };
        let id = |track: &usize| self.tracks[*track].id;
        let spread: Vec<Uuid> = whole.shifts.keys().map(id).collect();
        // With nothing left to spread, repeating an applied selection changes nothing.
        let Some(selection) = selection.filter(|_| !spread.is_empty()) else {
            return Ok(Plan { layout: whole.clone(), whole, spread, limits });
        };
        let refuse = |reason: String| CommandError::InvalidParams(format!("The selection can't be applied, so nothing was changed. {reason}"));
        let unknown: Vec<String> = selection.iter().filter(|id| !spread.contains(id)).map(Uuid::to_string).collect();
        let kept: Shifts = whole.shifts.iter().filter(|(track, _)| selection.contains(&id(track))).map(|(&track, &steps)| (track, steps)).collect();
        if unknown.is_empty() && kept.len() == whole.shifts.len() {
            return Ok(Plan { layout: whole.clone(), whole, spread, limits });
        }
        let (original, target) = (Layout::default(), self.target_gap_nm as f64);
        let orig_rows = self.rows(&original);
        let orig_tight = self.tight(&original, &orig_rows)?;
        let tight_tracks: BTreeSet<usize> = orig_tight.iter().flat_map(|t| t.pair).collect();
        if !unknown.is_empty() {
            let uncompleted_unknown: Vec<String> = selection
                .iter()
                .copied()
                .filter(|sel_id| !spread.contains(sel_id))
                .filter(|sel_id| {
                    !self
                        .tracks
                        .binary_search_by_key(sel_id, |track| track.id)
                        .is_ok_and(|at| self.addressed[at] && self.fixed[at].is_none() && !tight_tracks.contains(&at))
                })
                .map(|sel_id| sel_id.to_string())
                .collect();
            if !uncompleted_unknown.is_empty() {
                return Err(refuse(format!("These tracks do not move in this preview: {}.", uncompleted_unknown.join(", "))));
            }
            if kept.is_empty() {
                // Every selected track is in scope, movable and already has no below-target
                // opening; repeating it is a no-op even when other pairs in scope remain tight.
                for tight in orig_tight {
                    limits.entry(tight.pair).or_insert(Limit::NotSelected);
                }
                return Ok(Plan { whole, layout: Layout::default(), spread, limits });
            }
        }
        let explain = |limit: &Limit| refuse(format!("The remaining changes are not safe together: {}.", limit.value()));
        // Re-arrange with every unselected track frozen so the reduced plan keeps only moves
        // supporting an actual selected below-target opening (and its required push chain),
        // without committing orphan pushes or inventing unreviewed endpoint edits.
        let mut reduced_frozen = frozen;
        for at in 0..self.tracks.len() {
            if !kept.contains_key(&at) {
                reduced_frozen.entry(at).or_insert(Limit::NotSelected);
            }
        }
        let (layout, reduced_limits) = self.arrange(&reduced_frozen)?;
        let selected_in_tight = kept.keys().any(|track| tight_tracks.contains(track));
        if layout.shifts.is_empty() && !selected_in_tight {
            for (pair, limit) in reduced_limits {
                limits.entry(pair).or_insert(limit);
            }
            for tight in orig_tight {
                limits.entry(tight.pair).or_insert(Limit::NotSelected);
            }
            return Ok(Plan { whole, layout, spread, limits });
        }
        if !unknown.is_empty() {
            return Err(refuse(format!("These tracks do not move in this preview: {}.", unknown.join(", "))));
        }
        let active_kept: Shifts = kept
            .iter()
            .filter(|(track, _)| layout.shifts.contains_key(*track) || tight_tracks.contains(*track))
            .map(|(&track, &steps)| (track, steps))
            .collect();
        let placed = self.placed(&active_kept).map_err(|limit| explain(&limit))?;
        if let Some(track) = placed.keys().find(|track| whole.shifts.contains_key(*track) && !kept.contains_key(*track)) {
            return Err(refuse(format!("Track {} was left out but shares a corner with a selected track.", id(track))));
        }
        let kept_layout = Layout { shifts: active_kept, placed };
        if let Some(limit) = self.blocked(&kept_layout.placed, kept_layout.placed.keys().copied())? {
            return Err(explain(&limit));
        }
        let kept_rows = self.rows(&kept_layout);
        for &track in kept_layout.shifts.keys() {
            let Some(dir) = self.dirs[track] else { continue };
            let key = (self.tracks[track].layer, dir);
            let orig_row = &orig_rows[&key];
            let row = &kept_rows[&key];
            let mut nearby = BTreeSet::new();
            for side in [-1, 1] {
                nearby.extend(self.neighbours(&original, orig_row, track, side, target));
                nearby.extend(self.neighbours(&kept_layout, row, track, side, target));
            }
            for other in nearby {
                let old_gap = self.gap(&original, track, other);
                let new_gap = self.gap(&kept_layout, track, other);
                if new_gap < old_gap.min(target) - EPSILON_NM {
                    return Err(refuse(format!("The gap between {} and {} would become smaller.", id(&track), id(&other))));
                }
                if old_gap < target - EPSILON_NM && new_gap < target - EPSILON_NM && (new_gap - old_gap).abs() > EPSILON_NM {
                    return Err(refuse(format!(
                        "The gap between {} and {} would only open partway to {} nm because {} was left out; include both tracks or leave both out.",
                        id(&track),
                        id(&other),
                        new_gap.round() as i64,
                        id(&other),
                    )));
                }
            }
        }
        if layout.shifts.is_empty() {
            return Err(refuse("None of the selected tracks can open a gap to the target without excluded tracks.".into()));
        }
        if let Some((&track, _)) = layout.shifts.iter().find(|(track, steps)| kept.get(*track) != Some(*steps)) {
            return Err(refuse(format!("Track {}'s previewed move depends on excluded tracks; include them or leave it out.", id(&track))));
        }
        if let Some(track) = layout.placed.keys().find(|track| whole.shifts.contains_key(*track) && !layout.shifts.contains_key(*track)) {
            return Err(refuse(format!("Track {} was left out but shares a corner with a selected track.", id(track))));
        }
        if let Some((limit, _)) = self.board_limit(&layout, &mut before)? {
            return Err(explain(&limit));
        }
        for (pair, limit) in reduced_limits {
            limits.entry(pair).or_insert(limit);
        }
        let rows = self.rows(&layout);
        for tight in self.tight(&layout, &rows)? {
            limits.entry(tight.pair).or_insert(Limit::NotSelected);
        }
        Ok(Plan { whole, layout, spread, limits })
    }
}

/// One geometric straight leg obtained by coalescing consecutive co-directional collinear track
/// segments along a degree-2 chain, retaining every underlying track index for protection.
struct CoalescedLeg {
    tracks: Vec<usize>,
    p0: Point,
    p1: Point,
    anchor_len: f64,
    anchor_unit: (f64, f64),
}

fn segment_unit(p0: Point, p1: Point) -> Option<((f64, f64), f64)> {
    let (dx, dy) = ((p1.x_nm - p0.x_nm) as f64, (p1.y_nm - p0.y_nm) as f64);
    let len = dx.hypot(dy);
    (len > 0.).then_some(((dx / len, dy / len), len))
}

/// Whether extending `(a, b)` with `(b, c)` stays co-directional and collinear: exact integer
/// check for orthogonal, 45-degree and rational subdivisions, with <= 1 nm midpoint tolerance for
/// integer-rounded subdivisions of arbitrary-angle segments.
fn is_collinear_extension(a: Point, b: Point, c: Point, anchor_unit: (f64, f64)) -> bool {
    let (dx1, dy1) = (i128::from(b.x_nm - a.x_nm), i128::from(b.y_nm - a.y_nm));
    let (dx2, dy2) = (i128::from(c.x_nm - b.x_nm), i128::from(c.y_nm - b.y_nm));
    if dx1 * dy2 - dy1 * dx2 == 0 && dx1 * dx2 + dy1 * dy2 > 0 {
        return true;
    }
    let (Some((u1, _)), Some((u2, _)), Some((uc, len_c))) = (segment_unit(a, b), segment_unit(b, c), segment_unit(a, c)) else {
        return false;
    };
    let dot = |u: (f64, f64), v: (f64, f64)| u.0 * v.0 + u.1 * v.1;
    if dot(u1, u2) <= 0.9999 || dot(anchor_unit, u2) <= 0.9999 {
        return false;
    }
    let (bx, by) = ((b.x_nm - a.x_nm) as f64, (b.y_nm - a.y_nm) as f64);
    let along = bx * uc.0 + by * uc.1;
    let perp = (bx * uc.1 - by * uc.0).abs();
    along > 0. && along < len_c && perp <= 1.0
}

/// Coalesce consecutive co-directional collinear segments along one degree-2 chain into geometric
/// legs while preserving all underlying source track indices.
fn coalesce_chain(segs: &[(usize, Point, Point)], closed: bool) -> Vec<CoalescedLeg> {
    let mut legs: Vec<CoalescedLeg> = Vec::with_capacity(segs.len());
    for &(track, p0, p1) in segs {
        let Some((u, len)) = segment_unit(p0, p1) else { continue };
        if let Some(last) = legs.last_mut()
            && last.p1 == p0
            && is_collinear_extension(last.p0, last.p1, p1, last.anchor_unit)
        {
            last.tracks.push(track);
            last.p1 = p1;
            if len > last.anchor_len {
                last.anchor_len = len;
                last.anchor_unit = u;
            }
        } else {
            legs.push(CoalescedLeg { tracks: vec![track], p0, p1, anchor_len: len, anchor_unit: u });
        }
    }
    if closed && legs.len() >= 2 {
        let merge_wrap = match (legs.first(), legs.last()) {
            (Some(first), Some(last)) => {
                let anchor = if last.anchor_len >= first.anchor_len { last.anchor_unit } else { first.anchor_unit };
                last.p1 == first.p0 && is_collinear_extension(last.p0, last.p1, first.p1, anchor)
            }
            _ => false,
        };
        if merge_wrap
            && let Some(mut tail) = legs.pop()
            && let Some(first) = legs.first_mut()
        {
            tail.tracks.append(&mut first.tracks);
            first.tracks = tail.tracks;
            first.p0 = tail.p0;
            if tail.anchor_len > first.anchor_len {
                first.anchor_len = tail.anchor_len;
                first.anchor_unit = tail.anchor_unit;
            }
        }
    }
    legs
}

/// Marks segments of one coalesced unbranched same-layer, same-width, same-net chain that form a
/// standalone length-tuning structure: return-to-collinear-baseline meander bumps (including
/// across branched base joints where a legal spur joins a bump base, or with subdivided collinear
/// straight legs), standalone 7-segment chamfered bumps, or consecutive 180-degree serpentine
/// U-turns.
fn mark_tuned_chain(
    legs: &[CoalescedLeg],
    entry_candidates: &[(usize, Point, Point)],
    exit_candidates: &[(usize, Point, Point)],
    seeded: &mut [bool],
) {
    let m = legs.len();
    if m < 3 {
        return;
    }
    let unit_of = |p0: Point, p1: Point| segment_unit(p0, p1).map(|(u, _)| u);
    let units: Vec<Option<(f64, f64)>> = legs.iter().map(|leg| unit_of(leg.p0, leg.p1)).collect();
    let dot = |a: (f64, f64), b: (f64, f64)| a.0 * b.0 + a.1 * b.1;
    let cross = |a: (f64, f64), b: (f64, f64)| a.0 * b.1 - a.1 * b.0;
    let mut marked = vec![false; m];

    let is_bump = |origin: Point,
                   ui: (f64, f64),
                   exit_start: Point,
                   exit_end: Point,
                   uj: (f64, f64),
                   mid_legs: &[CoalescedLeg],
                   mid_units: &[Option<(f64, f64)>]|
     -> bool {
        if !(3..=7).contains(&mid_legs.len()) || dot(ui, uj) <= 0.99 {
            return false;
        }
        let normal = (ui.1, -ui.0);
        let offset = |pt: Point| {
            let (dx, dy) = ((pt.x_nm - origin.x_nm) as f64, (pt.y_nm - origin.y_nm) as f64);
            (dx * ui.0 + dy * ui.1, dx * normal.0 + dy * normal.1)
        };
        let (along_start, perp_start) = offset(exit_start);
        let (_, perp_end) = offset(exit_end);
        if along_start <= 0. || perp_start.abs() > 4. || perp_end.abs() > 4. {
            return false;
        }
        let mut side = 0.0_f64;
        for leg in &mid_legs[..mid_legs.len() - 1] {
            let (_, perp) = offset(leg.p1);
            if perp.abs() <= 4. {
                return false;
            }
            if side == 0. {
                side = perp.signum();
            } else if perp * side <= 0. {
                return false;
            }
        }
        if side == 0. {
            return false;
        }
        let rise_dir = (normal.0 * side, normal.1 * side);
        let fall_dir = (-rise_dir.0, -rise_dir.1);
        let mut stage = 0u8;
        for u in mid_units {
            let Some(uk) = *u else { continue };
            match stage {
                0 if dot(uk, rise_dir) > 0.99 => stage = 1,
                1 if dot(uk, ui) > 0.99 => stage = 2,
                2 if dot(uk, fall_dir) > 0.99 => stage = 3,
                _ => {}
            }
        }
        stage == 3
    };

    // Detector A1: Unbranched return-to-baseline bump (3 to 7 intervening geometric legs between
    // collinear co-directional entry/exit baseline legs).
    for i in 0..m {
        let Some(ui) = units[i] else { continue };
        for j in (i + 4)..=(i + 8).min(m - 1) {
            let Some(uj) = units[j] else { continue };
            if is_bump(legs[i].p1, ui, legs[j].p0, legs[j].p1, uj, &legs[(i + 1)..j], &units[(i + 1)..j]) {
                marked[i..=j].fill(true);
            }
        }
    }

    // Detector A2: Start joint branched (e.g. legal spur at the entry baseline/chamfer joint).
    if !entry_candidates.is_empty() && m >= 4 {
        for j in 3..=7.min(m - 1) {
            let Some(uj) = units[j] else { continue };
            for &(e_track, ep0, ep1) in entry_candidates {
                let Some(ui) = unit_of(ep0, ep1) else { continue };
                if is_bump(ep1, ui, legs[j].p0, legs[j].p1, uj, &legs[..j], &units[..j]) {
                    seeded[e_track] = true;
                    marked[..=j].fill(true);
                    break;
                }
            }
        }
    }

    // Detector A3: End joint branched (e.g. legal spur at the exit baseline/chamfer joint).
    if !exit_candidates.is_empty() && m >= 4 {
        for i in m.saturating_sub(8)..=(m - 4) {
            let Some(ui) = units[i] else { continue };
            for &(x_track, xp0, xp1) in exit_candidates {
                let Some(uj) = unit_of(xp0, xp1) else { continue };
                if is_bump(legs[i].p1, ui, xp0, xp1, uj, &legs[(i + 1)..], &units[(i + 1)..]) {
                    seeded[x_track] = true;
                    marked[i..].fill(true);
                    break;
                }
            }
        }
    }

    // Detector A4: Both base joints branched (`legs` is the 3..=7 geometric-leg bump between them).
    if (3..=7).contains(&m) && !entry_candidates.is_empty() && !exit_candidates.is_empty() {
        'both: for &(e_track, ep0, ep1) in entry_candidates {
            let Some(ui) = unit_of(ep0, ep1) else { continue };
            for &(x_track, xp0, xp1) in exit_candidates {
                let Some(uj) = unit_of(xp0, xp1) else { continue };
                if is_bump(ep1, ui, xp0, xp1, uj, legs, &units) {
                    seeded[e_track] = true;
                    seeded[x_track] = true;
                    marked.fill(true);
                    break 'both;
                }
            }
        }
    }

    // Detector C: Standalone 7-leg 45-degree chamfered bump returning to its baseline line even
    // when one or both baseline segments are missing or have another width.
    if m >= 7 {
        for k in 0..=(m - 7) {
            let (Some(u0), Some(u1), Some(u2), Some(u_top), Some(u4), Some(u5), Some(u6)) =
                (units[k], units[k + 1], units[k + 2], units[k + 3], units[k + 4], units[k + 5], units[k + 6])
            else {
                continue;
            };
            let normal = (u_top.1, -u_top.0);
            let origin = legs[k].p0;
            let offset = |pt: Point| {
                let (dx, dy) = ((pt.x_nm - origin.x_nm) as f64, (pt.y_nm - origin.y_nm) as f64);
                (dx * u_top.0 + dy * u_top.1, dx * normal.0 + dy * normal.1)
            };
            let (along_out, perp_out) = offset(legs[k + 6].p1);
            if along_out <= 0. || perp_out.abs() > 4. {
                continue;
            }
            let mut side = 0.0_f64;
            let mut one_sided = true;
            for leg in &legs[k..(k + 6)] {
                let (_, perp) = offset(leg.p1);
                if perp.abs() <= 4. {
                    one_sided = false;
                    break;
                }
                if side == 0. {
                    side = perp.signum();
                } else if perp * side <= 0. {
                    one_sided = false;
                    break;
                }
            }
            if !one_sided || side == 0. {
                continue;
            }
            let rise = (normal.0 * side, normal.1 * side);
            let fall = (-rise.0, -rise.1);
            let chamfered = dot(u0, u_top) > 0.5
                && dot(u0, rise) > 0.5
                && dot(u1, rise) > 0.99
                && dot(u2, u_top) > 0.5
                && dot(u2, rise) > 0.5
                && dot(u4, u_top) > 0.5
                && dot(u4, fall) > 0.5
                && dot(u5, fall) > 0.99
                && dot(u6, u_top) > 0.5
                && dot(u6, fall) > 0.5;
            if chamfered {
                marked[k..(k + 7)].fill(true);
            }
        }
    }

    // Detector B: Consecutive 180-degree hairpin U-turns forming a multi-bend serpentine/trombone.
    if m >= 5 {
        let mut u_turns: Vec<(usize, usize)> = Vec::new();
        for a in 0..m {
            let Some(ua) = units[a] else { continue };
            for b in (a + 2)..=(a + 4).min(m - 1) {
                let Some(ub) = units[b] else { continue };
                if dot(ua, ub) >= -0.99 {
                    continue;
                }
                let mut turn_sign = 0.0_f64;
                let mut consistent = true;
                for k in a..b {
                    let (Some(u0), Some(u1)) = (units[k], units[k + 1]) else {
                        consistent = false;
                        break;
                    };
                    let c = cross(u0, u1);
                    if c.abs() <= 0.05 {
                        consistent = false;
                        break;
                    }
                    if turn_sign == 0. {
                        turn_sign = c.signum();
                    } else if c * turn_sign <= 0. {
                        consistent = false;
                        break;
                    }
                }
                if consistent && turn_sign != 0. {
                    u_turns.push((a, b));
                    break;
                }
            }
        }
        for pair in u_turns.windows(2) {
            let ((a1, b1), (a2, b2)) = (pair[0], pair[1]);
            if a2 >= b1 && a2 - b1 <= 2 {
                marked[a1..=b2].fill(true);
            }
        }
    }

    for (leg, &hit) in legs.iter().zip(&marked) {
        if hit {
            for &track in &leg.tracks {
                seeded[track] = true;
            }
        }
    }
}

/// Returns the first regressed finding kind and any item names implicated in newly introduced
/// violations, or `None` when `after` proves no new DRC findings beyond `before`.
///
/// Matches `ProposalDrcReport::introduces_no_new_findings`: a clean candidate (`total == 0`) always
/// passes; otherwise both listings must be complete (`next.is_none()`), no per-kind count may
/// grow, and `diff_new_violations` must find zero added violations.
fn drc_regression(before: &Report, after: &Report) -> Option<(Kind, BTreeSet<String>)> {
    if after.total == 0 {
        return None;
    }
    let new_violations = crate::board::routing_proposal::diff_new_violations(&before.violations, &after.violations);
    if !new_violations.is_empty() {
        let finding = new_violations[0].kind;
        let items = new_violations.iter().filter(|v| v.kind == finding).flat_map(|v| v.items.iter().cloned()).collect();
        return Some((finding, items));
    }
    if let Some((&finding, _)) = after.counts.iter().find(|&(kind, count)| *count > before.counts.get(kind).copied().unwrap_or(0)) {
        return Some((finding, BTreeSet::new()));
    }
    if before.next.is_some() || after.next.is_some() {
        let finding = after.counts.keys().next().or_else(|| before.counts.keys().next()).copied().unwrap_or(Kind::UnsupportedGeometry);
        return Some((finding, BTreeSet::new()));
    }
    None
}

/// The planned changes of one request.
struct Plan {
    /// The full arrangement before any `selection` reduction.
    whole: Layout,
    /// The arrangement to apply, reduced to the selection when one is given.
    layout: Layout,
    /// Every track that moves when nothing is left out.
    spread: Vec<Uuid>,
    limits: BTreeMap<[usize; 2], Limit>,
}

impl Plan {
    fn report(&self, scene: &Scene<'_>, dry_run: bool, plan_token: &str) -> Result<Value, CommandError> {
        let (original, layout) = (Layout::default(), &self.layout);
        let id = |track: usize| scene.tracks[track].id;
        let mut budget = ReportBudget(scene.report_max_bytes);
        let mut charge = |value: &Value| -> Result<(), CommandError> {
            if !budget.charge(value) {
                return Err(scene.cap_exceeded());
            }
            Ok(())
        };
        let mut changes = Vec::with_capacity(layout.placed.len());
        for (&at, &[start, end]) in &layout.placed {
            let track = &scene.tracks[at];
            let row = json!({
                "track": track.id,
                "net": scene.object(at).net,
                "layer": track.layer,
                "change": if layout.shifts.contains_key(&at) { "moved" } else { "reshaped" },
                "shift_nm": (layout.steps(at).abs() as f64 * scene.step_nm(at)).round() as i64,
                "start": track.start,
                "end": track.end,
                "proposed_start": start,
                "proposed_end": end,
            });
            charge(&row)?;
            changes.push(row);
        }
        let gap_pairs = scene.reported_gaps(layout)?;
        let mut gaps = Vec::with_capacity(gap_pairs.len());
        for [a, b] in gap_pairs {
            let faced_before = scene.overlaps_in(&original, a, b).is_some();
            let faced_after = scene.overlaps_in(layout, a, b).is_some();
            let old_gap_nm = faced_before.then(|| scene.gap(&original, a, b).round() as i64);
            let proposed_gap_nm = faced_after.then(|| scene.gap(layout, a, b).round() as i64);
            let reached = !faced_after || scene.gap(layout, a, b) >= scene.target_gap_nm as f64 - EPSILON_NM;
            let fallback_limit;
            let limit = if reached {
                None
            } else if let Some(found) = self.limits.get(&[a, b]).or_else(|| self.limits.get(&[b, a])) {
                Some(found)
            } else {
                fallback_limit = scene.fixed[a]
                    .map(|reason| (a, reason))
                    .or_else(|| scene.fixed[b].map(|reason| (b, reason)))
                    .map(|(track, reason)| Limit::FixedTrack { track: id(track), reason });
                fallback_limit.as_ref()
            };
            let row = json!({
                "tracks": [id(a), id(b)],
                "nets": [scene.object(a).net, scene.object(b).net],
                "layer": scene.tracks[a].layer,
                "old_gap_nm": old_gap_nm,
                "proposed_gap_nm": proposed_gap_nm,
                "reached_target": reached,
                "limit": limit.map(Limit::value),
            });
            charge(&row)?;
            gaps.push(row);
        }
        let mut skipped: BTreeMap<Fixed, Vec<Uuid>> = BTreeMap::new();
        for (at, reason) in scene.fixed.iter().enumerate().filter_map(|(at, fixed)| Some((at, (*fixed)?))) {
            if scene.addressed[at] {
                skipped.entry(reason).or_default().push(id(at));
            }
        }
        let mut skipped_rows = Vec::with_capacity(skipped.len());
        for (reason, tracks) in &skipped {
            let row = json!({"reason": reason.reason(), "tracks": tracks});
            charge(&row)?;
            skipped_rows.push(row);
        }
        let mut retained = Vec::new();
        for (at, &addressed) in scene.addressed.iter().enumerate() {
            if addressed && !layout.placed.contains_key(&at) {
                let entry = json!(id(at));
                charge(&entry)?;
                retained.push(entry);
            }
        }
        let selected: Vec<Uuid> = layout.shifts.keys().map(|&at| id(at)).collect();
        let report = json!({
            "board": scene.target.board,
            "dry_run": dry_run,
            "changed": !layout.placed.is_empty(),
            "target_gap_nm": scene.target_gap_nm,
            "plan_token": plan_token,
            "spread": self.spread,
            "selected": selected,
            "changes": changes,
            "retained": retained,
            "gaps": gaps,
            "skipped": skipped_rows,
        });
        if !super::merge::report_fits(&report, scene.report_max_bytes) {
            return Err(scene.cap_exceeded());
        }
        Ok(report)
    }
}

impl Session {
    /// Preview or apply the spreading of parallel tracks to a target gap; see the module
    /// documentation.
    ///
    /// # Errors
    /// `StaleRevision` when `expected_revision` is not the current revision, `InvalidParams` for an
    /// apply without `selection` or matching `plan_token`, bad addressing or a selection that can't
    /// be applied exactly, `Unavailable` without an open project or when the board can't be checked,
    /// and `CapExceeded` when the report would be too large for a reply.
    pub(crate) fn spread_tracks(&mut self, params: &Value) -> Result<Value, CommandError> {
        self.spread_tracks_with_budget(params, MERGE_REPORT_MAX_BYTES)
    }

    fn spread_tracks_with_budget(&mut self, params: &Value, report_max_bytes: usize) -> Result<Value, CommandError> {
        self.check_revision(params)?;
        let project = self.snapshot().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
        let target = project.resolve_board(params.get("board").and_then(Value::as_str))?;
        let dry_run = params.get("dry_run").and_then(Value::as_bool) == Some(true);
        if dry_run && params.get("plan_token").is_some() {
            return Err(CommandError::InvalidParams("`plan_token` is only used when applying a preview, not with `dry_run: true`.".into()));
        }
        let supplied_token = if dry_run {
            None
        } else {
            if params.get("selection").is_none() {
                return Err(CommandError::InvalidParams(
                    "Applying needs `selection`: the tracks to move, from `spread` in a preview with `dry_run: true`.".into(),
                ));
            }
            let token = params.get("plan_token").and_then(Value::as_str).filter(|token| !token.is_empty()).ok_or_else(|| {
                CommandError::InvalidParams(
                    "Applying needs `plan_token` from a preview with `dry_run: true` so the request and proposed edits match.".into(),
                )
            })?;
            Some(token.to_owned())
        };
        let view = project.board_view(target).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let selection = params.get("selection").map(|_| named(view, params, "selection")).transpose()?;
        let query = self.clearance_query_with_rules(target, &json!({}))?;
        let scene = Scene::new(&project, view, target, &query, params, report_max_bytes)?;
        let plan = scene.plan(selection.as_ref())?;
        let revision = self.revision();
        let whole_token = scene.plan_token(revision, &plan.whole);
        let layout_token = scene.plan_token(revision, &plan.layout);
        if let Some(token) = supplied_token {
            if token == layout_token {
                // Exact preview match (full preview + full selection, reduced preview + same
                // selection, or no-op preview).
            } else if token == whole_token {
                let matches_whole = plan.layout.placed.is_empty()
                    || (selection.as_ref().is_some_and(|sel| sel.len() == plan.layout.shifts.len())
                        && plan.layout.placed.iter().all(|(at, ends)| plan.whole.placed.get(at) == Some(ends))
                        && plan.layout.shifts.iter().all(|(at, steps)| plan.whole.shifts.get(at) == Some(steps)));
                if !matches_whole {
                    return Err(CommandError::InvalidParams(
                        "The selection changes which tracks move or a dependent track's endpoints from the full preview; preview with this selection first and apply its `plan_token`.".into(),
                    ));
                }
            } else {
                return Err(CommandError::InvalidParams(
                    "`plan_token` does not match this request or its current proposed edits; preview again before applying.".into(),
                ));
            }
        }
        let report = plan.report(&scene, dry_run, &layout_token)?;
        if !dry_run && !plan.layout.placed.is_empty() {
            let next = scene.applied(&plan.layout.placed)?;
            self.change(next)?;
        }
        Ok(json!({"revision": self.revision(), "spread_tracks": report}))
    }
}

#[cfg(test)]
mod tests;
