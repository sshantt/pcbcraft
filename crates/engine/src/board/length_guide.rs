//! Read-only placement guide for authored maximum net length limits.
//!
//! For a target footprint at a candidate pose `(at, rotation, side)`, every active maximum length
//! limit connecting a pad on that footprint to a pad on another footprint induces a convex
//! feasible region for the footprint's origin under the chosen routing distance metric:
//!
//! - **Manhattan** (`|dx| + |dy| <= L`): an axis-aligned diamond (4 half-planes).
//! - **Octilinear** (`max(|dx|, |dy|) + (sqrt(2) - 1) * min(|dx|, |dy|) <= L`): a regular octagon
//!   matching 45-degree PCB routing (8 half-planes).
//!
//! Intersecting all active constraints yields the exact convex placement region for the footprint's
//! origin at that rotation and side, together with a live pass/fail evaluation and per-limit
//! estimated lengths and margins. No document state is modified.

use super::{
    Footprint, PinNumber, placed_point,
    power::resolve_net_membership_using,
    setup::Side,
    track::{pad_address, pad_address_schema},
    view::{BoardView, NetCounterpart},
};
use crate::{
    CommandError, ParamKind, Project, Session,
    nets::{
        ClassTarget, State,
        intent::{LengthKind, MAX_LENGTH_NM},
    },
    schematic::Point,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    ops::{Add, Neg, Sub},
};
use uuid::Uuid;

/// Read-only command name for querying the placement length guide of a footprint.
pub const PLACEMENT_LENGTH_GUIDE: &str = "pcb.placement_length_guide";

/// Format version of the `placement_length_guide` report payload.
pub const REPORT_VERSION: u32 = 1;

/// Maximum number of explicit or authored pad-pair length constraints evaluated in one query.
pub const MAX_LIMITS: usize = 64;

/// Basis string documenting that placement estimates use straight/metric pad-to-pad distance,
/// not routed copper length.
pub const ESTIMATED_BASIS: &str = "estimated_straight_path";

/// Routing distance metric used to build the placement region and evaluate pass/fail margins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// L1 (orthogonal 90-degree) routing distance: `|dx| + |dy|`.
    #[default]
    Manhattan,
    /// Octilinear (45-degree) routing distance: `max(|dx|, |dy|) + (sqrt(2) - 1) * min(|dx|, |dy|)`.
    Octilinear,
}

impl Metric {
    /// Canonical command and UI string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manhattan => "manhattan",
            Self::Octilinear => "octilinear",
        }
    }

    /// Parse a metric string from command input.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "manhattan" => Some(Self::Manhattan),
            "octilinear" => Some(Self::Octilinear),
            _ => None,
        }
    }
}

/// Candidate footprint placement pose evaluated against the guide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Pose {
    pub at: Point,
    pub rotation: u16,
    pub side: Side,
}

impl Pose {
    /// Construct a pose from canvas draft fields (`bottom: bool`).
    pub const fn from_placement(at: Point, rotation: u16, bottom: bool) -> Self {
        Self { at, rotation, side: if bottom { Side::Back } else { Side::Front } }
    }

    /// Whether the pose places the footprint on the back side of the board.
    pub const fn bottom(self) -> bool {
        matches!(self.side, Side::Back)
    }
}

/// Overall evaluation status of the placement length guide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuideStatus {
    /// Every evaluated limit is satisfied at the candidate pose.
    Pass,
    /// A feasible region exists, but at least one limit is exceeded at the candidate pose.
    Fail,
    /// No active maximum length limits apply to this footprint.
    NoLimits,
    /// The constraints have an empty intersection at this rotation and side.
    Unreachable,
    /// More authored pad pairs than can be evaluated; no partial result is shown.
    TooManyLimits,
    /// At least one authored maximum affecting this footprint cannot be mapped onto the board
    /// snapshot (for example, a pending board update or ambiguous net identity); no partial
    /// result is shown.
    Unavailable,
}

/// Evaluation of one `(near_pad, far_pad)` maximum length constraint at the candidate pose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LimitResult {
    /// Persistent net UUID when derived from authored electrical intent; `None` for explicit limits.
    pub net: Option<Uuid>,
    /// Display net name on this snapshot, if any.
    pub net_name: Option<String>,
    /// Pad number on the target footprint.
    pub near_pad: String,
    /// Board position of the near pad at the evaluated pose.
    pub near_position: Point,
    /// Canonical footprint ID of the anchored far pad.
    pub far_footprint: String,
    /// Reference designator of the far footprint, if present.
    pub far_reference: Option<String>,
    /// Pad number on the far footprint.
    pub far_pad: String,
    /// Current board position of the far pad.
    pub far_position: Point,
    /// Maximum allowed length in nanometres.
    pub max_length_nm: i64,
    /// Estimated distance between `near_position` and `far_position` under `metric`, in nanometres.
    pub estimated_length_nm: i64,
    /// `max_length_nm - estimated_length_nm`: nonnegative when passing, negative when over limit.
    pub margin_nm: i64,
    /// Whether this individual constraint passes (`margin_nm >= 0`).
    pub pass: bool,
}

/// Complete placement length guide report shared by `pcb.placement_length_guide` and the GUI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GuideReport {
    pub version: u32,
    pub board: Uuid,
    pub footprint: String,
    pub reference: Option<String>,
    pub metric: Metric,
    pub basis: &'static str,
    pub pose: Pose,
    pub status: GuideStatus,
    pub pass: bool,
    pub min_margin_nm: Option<i64>,
    /// Vertices of the convex feasible placement region for the footprint origin in board
    /// nanometres (counter-clockwise), or `None` for `no_limits`, `unreachable`, `too_many_limits`
    /// or `unavailable`.
    pub region: Option<Vec<Point>>,
    pub reason: Option<String>,
    pub limits: Vec<LimitResult>,
    pub warnings: Vec<String>,
}

/// One resolved constraint ready for geometric clipping and distance evaluation.
#[derive(Clone, Debug)]
struct ResolvedLimit {
    net: Option<Uuid>,
    net_name: Option<String>,
    near_pad: String,
    near_local: Point,
    far_footprint: String,
    far_reference: Option<String>,
    far_pad: String,
    far_position: Point,
    max_length_nm: i64,
}

/// Catalog schema for the optional `metric` parameter.
pub(crate) fn metric_schema() -> Value {
    json!({"type": "string", "enum": ["manhattan", "octilinear"], "default": "manhattan"})
}

/// Validate the optional `metric` parameter.
pub(crate) fn validate_metric(value: &Value) -> Result<(), &'static str> {
    value.as_str().and_then(Metric::parse).map(|_| ()).ok_or("must be manhattan or octilinear")
}

/// Catalog schema for the optional `pose` parameter.
pub(crate) fn pose_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "at": ParamKind::Point.schema(),
            "rotation": ParamKind::BoardRotation.schema(),
            "side": ParamKind::BoardSide.schema(),
        }
    })
}

/// Validate the optional `pose` parameter.
pub(crate) fn validate_pose(value: &Value) -> Result<(), &'static str> {
    let Some(object) = value.as_object() else {
        return Err("must be an object with optional at, rotation and side fields");
    };
    for (key, field) in object {
        match key.as_str() {
            "at" => ParamKind::Point.validate(field)?,
            "rotation" => ParamKind::BoardRotation.validate(field)?,
            "side" => ParamKind::BoardSide.validate(field)?,
            _ => return Err("pose may only contain at, rotation and side"),
        }
    }
    Ok(())
}

/// Catalog schema for the optional explicit `limits` override array.
pub(crate) fn limits_schema() -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": MAX_LIMITS,
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["near_pad", "far", "max_length_nm"],
            "properties": {
                "near_pad": {"type": "string", "pattern": "^[A-Za-z0-9+_-]{1,8}$"},
                "far": pad_address_schema(),
                "max_length_nm": {"type": "integer", "minimum": 1, "maximum": MAX_LENGTH_NM},
            }
        }
    })
}

/// Validate the optional explicit `limits` override array.
pub(crate) fn validate_limits(value: &Value) -> Result<(), &'static str> {
    let Some(items) = value.as_array() else {
        return Err("must be an array of 1 to 64 length limits");
    };
    if items.is_empty() || items.len() > MAX_LIMITS {
        return Err("must contain 1 to 64 length limits");
    }
    for item in items {
        let Some(object) = item.as_object() else {
            return Err("each limit must be an object with near_pad, far and max_length_nm");
        };
        if object.len() != 3 {
            return Err("each limit must contain only near_pad, far and max_length_nm");
        }
        let Some(near_pad) = object.get("near_pad").and_then(Value::as_str) else {
            return Err("near_pad must be a valid pad number");
        };
        if PinNumber::new(near_pad).is_none() {
            return Err("near_pad must be a valid pad number");
        }
        let Some(far) = object.get("far") else {
            return Err("far must be a valid pad address");
        };
        if pad_address(far).is_none() {
            return Err("far must be a valid pad address");
        }
        let Some(max_length) = object.get("max_length_nm").and_then(Value::as_i64) else {
            return Err("max_length_nm must be a whole number of nanometres from 1 to 10000000000");
        };
        if !(1..=MAX_LENGTH_NM).contains(&max_length) {
            return Err("max_length_nm must be a whole number of nanometres from 1 to 10000000000");
        }
    }
    Ok(())
}

/// Parse an optional `pose` override onto the footprint's current placement pose.
fn parse_pose(footprint: &Footprint, value: Option<&Value>) -> Result<Pose, CommandError> {
    let mut pose = Pose::from_placement(Point { x_nm: footprint.x_nm, y_nm: footprint.y_nm }, footprint.rotation, footprint.bottom);
    let Some(object) = value.and_then(Value::as_object) else {
        return Ok(pose);
    };
    if let Some(at) = object.get("at") {
        let x_nm = at["x_nm"].as_i64().ok_or_else(|| CommandError::InvalidParams("pose.at.x_nm must be an integer".into()))?;
        let y_nm = at["y_nm"].as_i64().ok_or_else(|| CommandError::InvalidParams("pose.at.y_nm must be an integer".into()))?;
        pose.at = Point { x_nm, y_nm };
    }
    if let Some(rotation) = object.get("rotation") {
        let degrees = rotation
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .filter(|&value| value < 360)
            .ok_or_else(|| CommandError::InvalidParams("pose.rotation must be 0..=359".into()))?;
        pose.rotation = degrees;
    }
    if let Some(side) = object.get("side") {
        pose.side = match side.as_str() {
            Some("front") => Side::Front,
            Some("back") => Side::Back,
            _ => return Err(CommandError::InvalidParams("pose.side must be front or back".into())),
        };
    }
    Ok(pose)
}

enum Resolution {
    Complete(Vec<ResolvedLimit>),
    Overflow,
    Unavailable(String),
}

/// Reason category when an authored maximum affecting the target cannot be mapped onto the board.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UnresolvedKind {
    PendingUpdate,
    Ambiguous,
    NoCounterpart,
}

/// Format a deterministic, concise reason when one or more authored maxima affecting the target
/// cannot be evaluated on this board snapshot.
fn format_unresolved_reason(unresolved: &[(UnresolvedKind, String)]) -> String {
    let (kind, first) = &unresolved[0];
    let count = unresolved.len();
    let uniform = unresolved.iter().all(|(other, _)| other == kind);
    if !uniform {
        return if unresolved.iter().any(|(other, _)| *other == UnresolvedKind::PendingUpdate) {
            format!(
                "{count} limited nets (including {first}) cannot be mapped onto this board snapshot while a board update or identity resolution is pending."
            )
        } else {
            format!(
                "{count} limited nets (including {first}) cannot be mapped onto this board snapshot; resolve them before evaluating placement length limits."
            )
        };
    }
    match (kind, count) {
        (UnresolvedKind::PendingUpdate, 1) => {
            format!("Board update is pending for net {first}; update the board before evaluating placement length limits.")
        }
        (UnresolvedKind::PendingUpdate, n) => {
            format!("Board update is pending for {n} limited nets (including {first}); update the board before evaluating placement length limits.")
        }
        (UnresolvedKind::Ambiguous, 1) => {
            format!("Net {first} has an ambiguous identity after a schematic edit; resolve it before evaluating placement length limits.")
        }
        (UnresolvedKind::Ambiguous, n) => {
            format!(
                "{n} limited nets (including {first}) have unresolved schematic identities; resolve them before evaluating placement length limits."
            )
        }
        (UnresolvedKind::NoCounterpart, 1) => {
            format!("Net {first} has an active maximum length limit with no board counterpart; placement was not evaluated.")
        }
        (UnresolvedKind::NoCounterpart, n) => {
            format!("{n} limited nets (including {first}) have no board counterpart; placement was not evaluated.")
        }
    }
}

/// Resolve authored `max_length_nm` constraints from `project.net_registry` for `target_id`.
fn resolve_authored_limits(project: &Project, view: BoardView<'_>, target_placement: &Footprint, target_id: &str) -> (Resolution, Vec<String>) {
    let mut warnings = Vec::new();
    let authored: Vec<(&crate::nets::Record, i64)> = project
        .net_registry
        .records
        .iter()
        .filter(|record| matches!(record.state, State::Active {} | State::Ambiguous { .. }))
        .filter_map(|record| {
            record.authored_intent.length_limits().find_map(|(kind, limit)| (kind == LengthKind::Maximum).then_some((record, limit)))
        })
        .collect();
    if authored.is_empty() {
        return (Resolution::Complete(Vec::new()), warnings);
    }

    let counterparts = view.net_counterparts();
    let connectivity = project.borrowed_electrical_connectivity();
    let scope = project.net_scope();
    let target_symbols: BTreeSet<u64> = target_placement
        .schematic_owner()
        .into_iter()
        .flat_map(|owner| project.all_symbols().filter(move |symbol| symbol.component == owner).map(|symbol| symbol.ordinal))
        .collect();
    let target_terminals: BTreeSet<&str> = target_placement.terminals_by_pad().into_values().collect();
    let touches_target = |net_index: usize| -> bool {
        !target_symbols.is_empty()
            && !target_terminals.is_empty()
            && connectivity
                .nets
                .get(net_index)
                .is_some_and(|pins| pins.iter().any(|pin| target_symbols.contains(&pin.symbol) && target_terminals.contains(pin.number())))
    };

    let mut by_membership: BTreeMap<usize, Vec<(Uuid, Option<String>, i64)>> = BTreeMap::new();
    let mut unresolved: Vec<(UnresolvedKind, String)> = Vec::new();
    for (record, max_length_nm) in authored {
        match &record.state {
            State::Active {} => {
                let target = ClassTarget::Persistent { project: project.id(), scope, net: record.id };
                if let Ok((membership, _)) = resolve_net_membership_using(project, &target, |index| counterparts.schematic_to_board(index)) {
                    let net_name = view.net_membership_name(membership);
                    by_membership.entry(membership).or_default().push((record.id, net_name, max_length_nm));
                } else if let Some(s_idx) =
                    project.anchor_endpoint(&record.primary).and_then(|endpoint| connectivity.net_index_for_endpoint(endpoint))
                    && touches_target(s_idx)
                {
                    let label = connectivity.borrowed_net_name(s_idx).map(str::to_owned).unwrap_or_else(|| record.id.to_string());
                    let kind = match counterparts.schematic_to_board(s_idx) {
                        NetCounterpart::PendingUpdate => UnresolvedKind::PendingUpdate,
                        NetCounterpart::Matched(_) | NetCounterpart::Unavailable => UnresolvedKind::NoCounterpart,
                    };
                    unresolved.push((kind, label));
                }
            }
            State::Ambiguous { branches, .. } => {
                let affects = branches.iter().any(|&branch_id| {
                    project
                        .net_registry
                        .record(branch_id)
                        .filter(|branch| matches!(branch.state, State::Active {}))
                        .and_then(|branch| project.anchor_endpoint(&branch.primary))
                        .and_then(|endpoint| connectivity.net_index_for_endpoint(endpoint))
                        .is_some_and(touches_target)
                });
                if affects {
                    unresolved.push((UnresolvedKind::Ambiguous, record.id.to_string()));
                }
            }
            State::Retired { .. } => {}
        }
    }

    if !unresolved.is_empty() {
        return (Resolution::Unavailable(format_unresolved_reason(&unresolved)), warnings);
    }
    if by_membership.is_empty() {
        return (Resolution::Complete(Vec::new()), warnings);
    }

    let Some(target_view) = view.footprint(target_id) else {
        return (Resolution::Complete(Vec::new()), warnings);
    };
    let mut near_pads: BTreeMap<usize, Vec<(String, Point)>> = BTreeMap::new();
    for pad in &target_view.pads {
        let Some(membership) = pad.net_membership else {
            continue;
        };
        if !by_membership.contains_key(&membership) {
            continue;
        }
        let Some(pin) = PinNumber::new(&pad.number) else {
            continue;
        };
        let Some(local) = target_placement.pad_local_position(pin, &project.board) else {
            continue;
        };
        near_pads.entry(membership).or_default().push((pad.number.clone(), local));
    }
    if near_pads.is_empty() {
        return (Resolution::Complete(Vec::new()), warnings);
    }

    let mut limits = Vec::new();
    let mut connected = BTreeSet::new();
    for fp in view.footprints() {
        if fp.id == target_id {
            continue;
        }
        for pad in &fp.pads {
            let Some(membership) = pad.net_membership else {
                continue;
            };
            let Some(near_list) = near_pads.get(&membership) else {
                continue;
            };
            connected.insert(membership);
            for (net_id, net_name, max_length_nm) in &by_membership[&membership] {
                for (near_pad, near_local) in near_list {
                    // A prefix cannot establish feasibility. Stop before allocating pair 65.
                    if limits.len() == MAX_LIMITS {
                        return (Resolution::Overflow, warnings);
                    }
                    limits.push(ResolvedLimit {
                        net: Some(*net_id),
                        net_name: net_name.clone(),
                        near_pad: near_pad.clone(),
                        near_local: *near_local,
                        far_footprint: fp.id.clone(),
                        far_reference: Some(fp.reference.as_ref().to_owned()),
                        far_pad: pad.number.clone(),
                        far_position: pad.center,
                        max_length_nm: *max_length_nm,
                    });
                }
            }
        }
    }

    for membership in near_pads.keys().filter(|key| !connected.contains(*key)) {
        for (net_id, net_name, _) in &by_membership[membership] {
            let label = net_name.as_deref().map_or_else(|| net_id.to_string(), str::to_owned);
            warnings.push(format!("Net {label} has a maximum length limit but no pad on another footprint."));
        }
    }

    // Deterministic order: tightest limits first, then net/pad names.
    limits.sort_by(|a, b| {
        a.max_length_nm
            .cmp(&b.max_length_nm)
            .then_with(|| a.net_name.cmp(&b.net_name))
            .then_with(|| a.near_pad.cmp(&b.near_pad))
            .then_with(|| a.far_footprint.cmp(&b.far_footprint))
            .then_with(|| a.far_pad.cmp(&b.far_pad))
    });
    (Resolution::Complete(limits), warnings)
}

/// Resolve explicit what-if `limits` against the board snapshot.
fn resolve_explicit_limits(
    project: &Project,
    view: BoardView<'_>,
    target_placement: &Footprint,
    target_id: &str,
    raw_limits: &[Value],
) -> Result<Vec<ResolvedLimit>, CommandError> {
    let mut resolved = Vec::with_capacity(raw_limits.len());
    for item in raw_limits {
        let near_pad_str = item["near_pad"].as_str().ok_or_else(|| CommandError::InvalidParams("near_pad must be a pad number".into()))?;
        let near_pin = PinNumber::new(near_pad_str).ok_or_else(|| CommandError::InvalidParams(format!("invalid near_pad `{near_pad_str}`")))?;
        let near_local = target_placement
            .pad_local_position(near_pin, &project.board)
            .ok_or_else(|| CommandError::NotFound(format!("unknown pad `{near_pad_str}` on `{target_id}`")))?;
        let far = pad_address(&item["far"]).ok_or_else(|| CommandError::InvalidParams("far must be a valid pad address".into()))?;
        let far_fp_id = format!("footprint-{}", far.footprint);
        if far_fp_id == target_id {
            return Err(CommandError::InvalidParams("far pad must belong to a different footprint than the moved target".into()));
        }
        let far_view = view.footprint(&far_fp_id).ok_or_else(|| CommandError::NotFound(format!("unknown far footprint `{far_fp_id}`")))?;
        let far_pad_str = far.number.as_str();
        let far_pad_view = far_view
            .pads
            .iter()
            .find(|pad| pad.number == far_pad_str)
            .ok_or_else(|| CommandError::NotFound(format!("unknown pad `{far_pad_str}` on `{far_fp_id}`")))?;
        let max_length_nm = item["max_length_nm"].as_i64().ok_or_else(|| CommandError::InvalidParams("max_length_nm must be an integer".into()))?;
        resolved.push(ResolvedLimit {
            net: None,
            net_name: far_pad_view.net.clone(),
            near_pad: near_pad_str.to_owned(),
            near_local,
            far_footprint: far_fp_id,
            far_reference: Some(far_view.reference.into_owned()),
            far_pad: far_pad_str.to_owned(),
            far_position: far_pad_view.center,
            max_length_nm,
        });
    }
    Ok(resolved)
}

/// Exact element `a + b * sqrt(2)` in `Z[sqrt(2)]`.
///
/// Using exact quadratic integers keeps octilinear half-plane intersection, integer-grid
/// feasibility, and distance evaluation under one shared boundary policy without floating-point
/// drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Quad2 {
    a: i128,
    b: i128,
}

impl Quad2 {
    const ZERO: Self = Self { a: 0, b: 0 };
    const ONE: Self = Self { a: 1, b: 0 };
    const NEG_ONE: Self = Self { a: -1, b: 0 };
    /// `k = sqrt(2) - 1`.
    const K: Self = Self { a: -1, b: 1 };
    /// `-k = 1 - sqrt(2)`.
    const NEG_K: Self = Self { a: 1, b: -1 };
    /// `1 / k = sqrt(2) + 1 = 2 + k`.
    const INV_K: Self = Self { a: 1, b: 1 };
    /// `sqrt(2)`.
    const SQRT2: Self = Self { a: 0, b: 1 };

    const fn from_int(a: i128) -> Self {
        Self { a, b: 0 }
    }

    const fn scale(self, k: i128) -> Self {
        Self { a: self.a * k, b: self.b * k }
    }

    const fn mul(self, rhs: Self) -> Self {
        Self { a: self.a * rhs.a + 2 * self.b * rhs.b, b: self.a * rhs.b + self.b * rhs.a }
    }

    const fn conj(self) -> Self {
        Self { a: self.a, b: -self.b }
    }

    const fn norm(self) -> i128 {
        self.a * self.a - 2 * self.b * self.b
    }

    fn sign(self) -> i8 {
        if self.a == 0 && self.b == 0 {
            return 0;
        }
        if self.a >= 0 && self.b >= 0 {
            return 1;
        }
        if self.a <= 0 && self.b <= 0 {
            return -1;
        }
        let aa = self.a.unsigned_abs() * self.a.unsigned_abs();
        let bb2 = 2 * self.b.unsigned_abs() * self.b.unsigned_abs();
        if self.a > 0 {
            if aa > bb2 { 1 } else { -1 }
        } else if bb2 > aa {
            1
        } else {
            -1
        }
    }

    fn floor_int(self) -> i128 {
        if self.b == 0 {
            return self.a;
        }
        let mag = self.b.unsigned_abs();
        let t = (2 * mag * mag).isqrt() as i128;
        if self.b > 0 { self.a + t } else { self.a - (t + 1) }
    }

    fn floor_div(self, d: i128) -> i128 {
        self.floor_int().div_euclid(d)
    }

    fn ceil_div(self, d: i128) -> i128 {
        -((-self).floor_div(d))
    }
}

impl Add for Quad2 {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self { a: self.a + rhs.a, b: self.b + rhs.b }
    }
}

impl Sub for Quad2 {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self { a: self.a - rhs.a, b: self.b - rhs.b }
    }
}

impl Neg for Quad2 {
    type Output = Self;
    fn neg(self) -> Self {
        Self { a: -self.a, b: -self.b }
    }
}

impl PartialOrd for Quad2 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Quad2 {
    fn cmp(&self, other: &Self) -> Ordering {
        (*self - *other).sign().cmp(&0)
    }
}

/// The 8 outward normals of an octilinear ball in counter-clockwise order:
/// `nx * x + ny * y <= L`, where opposite faces are `j` and `j + 4`.
const OCTI_NORMALS: [(Quad2, Quad2); 8] = [
    (Quad2::ONE, Quad2::K),
    (Quad2::K, Quad2::ONE),
    (Quad2::NEG_K, Quad2::ONE),
    (Quad2::NEG_ONE, Quad2::K),
    (Quad2::NEG_ONE, Quad2::NEG_K),
    (Quad2::NEG_K, Quad2::NEG_ONE),
    (Quad2::K, Quad2::NEG_ONE),
    (Quad2::ONE, Quad2::NEG_K),
];

/// Evaluate distance between two board points in nanometres under `metric`.
///
/// For Manhattan, the distance is exact. For octilinear, the distance is exact when axis-aligned
/// (`minor == 0`) and rounded up (`ceil`) otherwise so that `metric_distance_nm(a, b, Octilinear)
/// <= L` holds if and only if the exact continuous distance `major + (sqrt(2) - 1) * minor <= L`.
pub(crate) fn metric_distance_nm(a: Point, b: Point, metric: Metric) -> i64 {
    let dx = (i128::from(a.x_nm) - i128::from(b.x_nm)).abs();
    let dy = (i128::from(a.y_nm) - i128::from(b.y_nm)).abs();
    match metric {
        Metric::Manhattan => (dx + dy).min(i128::from(i64::MAX)) as i64,
        Metric::Octilinear => {
            let (major, minor) = if dx >= dy { (dx, dy) } else { (dy, dx) };
            if major >= i128::from(i64::MAX) {
                return i64::MAX;
            }
            let dist = if minor == 0 {
                major
            } else {
                let m = minor as u128;
                (major - minor) + (2 * m * m).isqrt() as i128 + 1
            };
            dist.min(i128::from(i64::MAX)) as i64
        }
    }
}

/// Midpoint of an ordered integer interval `[lo, hi]` without overflow.
const fn midpoint_i128(lo: i128, hi: i128) -> i128 {
    lo + (hi - lo) / 2
}

/// Counter-clockwise convex hull of distinct integer points (1 point, 2-point segment, or polygon).
fn convex_hull(mut points: Vec<Point>) -> Vec<Point> {
    points.sort_by_key(|p| (p.x_nm, p.y_nm));
    points.dedup();
    if points.len() <= 2 {
        return points;
    }
    let cross = |o: Point, a: Point, b: Point| -> i128 {
        (i128::from(a.x_nm) - i128::from(o.x_nm)) * (i128::from(b.y_nm) - i128::from(o.y_nm))
            - (i128::from(a.y_nm) - i128::from(o.y_nm)) * (i128::from(b.x_nm) - i128::from(o.x_nm))
    };
    let mut lower = Vec::with_capacity(points.len());
    for &p in &points {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper = Vec::with_capacity(points.len());
    for &p in points.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Clamp relative `(x, y)` shifted by `(ref_x, ref_y)` into a board `Point`.
fn shifted_point(ref_x: i128, ref_y: i128, rel_x: i128, rel_y: i128) -> Point {
    Point {
        x_nm: (ref_x + rel_x).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
        y_nm: (ref_y + rel_y).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
    }
}

/// Exact integer convex hull of the Manhattan intersection in rotated coordinates `u = x + y`,
/// `v = x - y`. Every returned vertex is a feasible integer board origin.
fn intersect_manhattan(ref_x: i128, ref_y: i128, balls: &[(i128, i128, i128)]) -> Option<Vec<Point>> {
    let mut u_min = i128::MIN;
    let mut u_max = i128::MAX;
    let mut v_min = i128::MIN;
    let mut v_max = i128::MAX;
    for &(rx, ry, limit) in balls {
        u_min = u_min.max(rx + ry - limit);
        u_max = u_max.min(rx + ry + limit);
        v_min = v_min.max(rx - ry - limit);
        v_max = v_max.min(rx - ry + limit);
    }
    if u_min > u_max || v_min > v_max {
        return None;
    }
    let mut corners = Vec::with_capacity(8);
    for parity in [0_i128, 1] {
        // Integer points satisfy u = 2*U + parity and v = 2*V + parity, so x = U + V + parity
        // and y = U - V.
        let u_lo = (u_min - parity + 1).div_euclid(2);
        let u_hi = (u_max - parity).div_euclid(2);
        let v_lo = (v_min - parity + 1).div_euclid(2);
        let v_hi = (v_max - parity).div_euclid(2);
        if u_lo <= u_hi && v_lo <= v_hi {
            for u in [u_lo, u_hi] {
                for v in [v_lo, v_hi] {
                    corners.push(shifted_point(ref_x, ref_y, u + v + parity, u - v));
                }
            }
        }
    }
    if corners.is_empty() {
        return None;
    }
    Some(convex_hull(corners))
}

/// Exact integer `x` range `[x_lo, x_hi]` satisfying `denom * (nx * x + ny * y) <= bounds[j]`
/// across all 8 octilinear half-planes at integer `y`.
fn octi_x_interval_at_y(bounds: &[Quad2; 8], y: i128, denom: i128) -> (i128, i128) {
    let dy = denom * y;
    let qy = Quad2::from_int(dy);
    let ky = Quad2::K.scale(dy);
    let hi = (bounds[0] - ky)
        .floor_div(denom)
        .min((bounds[7] + ky).floor_div(denom))
        .min((bounds[1] - qy).mul(Quad2::INV_K).floor_div(denom))
        .min((bounds[6] + qy).mul(Quad2::INV_K).floor_div(denom));
    let lo = (ky - bounds[3])
        .ceil_div(denom)
        .max((-ky - bounds[4]).ceil_div(denom))
        .max((qy - bounds[2]).mul(Quad2::INV_K).ceil_div(denom))
        .max((-qy - bounds[5]).mul(Quad2::INV_K).ceil_div(denom));
    (lo, hi)
}

/// Smallest integer `m in 0..=limit_m` such that there exists an integer `n` with
/// `lo <= denom * (m * k - n) <= hi`, where `k = sqrt(2) - 1`. Each recursive step reduces
/// `limit_m` by a factor of at least `k < 0.42`, so this finishes in at most 32 steps for all
/// legal board limits (`<= 2e10` nm).
fn first_hit_k(mut lo: Quad2, mut hi: Quad2, denom: i128, limit_m: i128) -> Option<i128> {
    if lo.ceil_div(denom) <= hi.floor_div(denom) {
        return Some(0);
    }
    if limit_m <= 0 {
        return None;
    }
    let s = lo.floor_div(denom);
    lo = lo - Quad2::from_int(s * denom);
    hi = hi - Quad2::from_int(s * denom);
    let n_hi = (Quad2::K.scale(limit_m * denom) - lo).floor_div(denom);
    if n_hi < 0 {
        return None;
    }
    let n_safe = (Quad2::K.scale(limit_m * denom) - hi).floor_div(denom);
    if n_safe >= 0
        && let Some(sub) = first_hit_k(-hi.mul(Quad2::INV_K), -lo.mul(Quad2::INV_K), denom, n_safe)
    {
        return Some((Quad2::from_int(sub * denom) + lo).mul(Quad2::INV_K).ceil_div(denom));
    }
    for n in (n_safe + 1).max(0)..=n_hi {
        let m_lo = (Quad2::from_int(n * denom) + lo).mul(Quad2::INV_K).ceil_div(denom);
        let m_hi = limit_m.min((Quad2::from_int(n * denom) + hi).mul(Quad2::INV_K).floor_div(denom));
        if m_lo <= m_hi && m_lo >= 1 {
            return Some(m_lo);
        }
    }
    None
}

/// Largest integer `m in 0..=limit_m` such that there exists an integer `n` with
/// `lo <= denom * (m * k - n) <= hi`, where `k = sqrt(2) - 1`.
fn last_hit_k(lo: Quad2, hi: Quad2, denom: i128, limit_m: i128) -> Option<i128> {
    let shift = Quad2::K.scale(limit_m * denom);
    first_hit_k(shift - hi, shift - lo, denom, limit_m).map(|rev| limit_m - rev)
}

/// Non-empty integer interval `[lo, hi]` along one coordinate slice `coord`.
#[derive(Clone, Copy)]
struct LatticeSlice {
    lo: i128,
    hi: i128,
    coord: i128,
}

/// Exact continuous vertices (scaled by `8 * denom`) of the octilinear half-plane system
/// `denom * (nx * x + ny * y) <= bounds[j]`.
fn octi_vertices_scaled(bounds: &[Quad2; 8]) -> Vec<(Quad2, Quad2)> {
    for j in 0..4 {
        if (bounds[j] + bounds[j + 4]).sign() < 0 {
            return Vec::new();
        }
    }
    let mut verts: Vec<(Quad2, Quad2)> = Vec::with_capacity(8);
    for i in 0..8 {
        let (nx1, ny1) = OCTI_NORMALS[i];
        for j in (i + 1)..8 {
            if j - i == 4 {
                continue;
            }
            let (nx2, ny2) = OCTI_NORMALS[j];
            let det = nx1.mul(ny2) - ny1.mul(nx2);
            let norm = det.norm();
            // Every non-parallel pair of octilinear normals has det norm dividing 8, so
            // multiplying by `det.conj() * (8 / norm)` gives an exact positive denominator of 8.
            let inv_det8 = det.conj().scale(8 / norm);
            let x8 = (bounds[i].mul(ny2) - ny1.mul(bounds[j])).mul(inv_det8);
            let y8 = (nx1.mul(bounds[j]) - bounds[i].mul(nx2)).mul(inv_det8);
            let feasible = (0..8).all(|m| {
                if m == i || m == j {
                    return true;
                }
                let (nxm, nym) = OCTI_NORMALS[m];
                nxm.mul(x8) + nym.mul(y8) <= bounds[m].scale(8)
            });
            if feasible && !verts.contains(&(x8, y8)) {
                verts.push((x8, y8));
            }
        }
    }
    verts
}

/// Exact minimum-`y` and maximum-`y` feasible lattice slices for
/// `denom * (nx * x + ny * y) <= bounds[j]`, or `None` iff no integer point satisfies all 8 faces.
fn octi_min_max_y(bounds: &[Quad2; 8], denom: i128) -> Option<(LatticeSlice, LatticeSlice)> {
    let verts = octi_vertices_scaled(bounds);
    let first = verts.first()?;
    let scale = 8 * denom;
    let (mut min_x, mut max_x) = (first.0, first.0);
    let (mut min_y, mut max_y) = (first.1, first.1);
    let mut uniq_y = Vec::with_capacity(verts.len());
    for &(xv, yv) in &verts {
        if xv < min_x {
            min_x = xv;
        }
        if xv > max_x {
            max_x = xv;
        }
        if yv < min_y {
            min_y = yv;
        }
        if yv > max_y {
            max_y = yv;
        }
        if !uniq_y.contains(&yv) {
            uniq_y.push(yv);
        }
    }
    let x_lo = min_x.ceil_div(scale);
    let x_hi = max_x.floor_div(scale);
    let y_lo = min_y.ceil_div(scale);
    let y_hi = max_y.floor_div(scale);
    if x_lo > x_hi || y_lo > y_hi {
        return None;
    }
    uniq_y.sort();

    let mut best_min: Option<LatticeSlice> = None;
    let mut best_max: Option<LatticeSlice> = None;
    let mut consider = |y: i128| {
        if !(y_lo..=y_hi).contains(&y) {
            return;
        }
        let (lo, hi) = octi_x_interval_at_y(bounds, y, denom);
        if lo <= hi {
            if best_min.is_none_or(|cur| y < cur.coord) {
                best_min = Some(LatticeSlice { lo, hi, coord: y });
            }
            if best_max.is_none_or(|cur| y > cur.coord) {
                best_max = Some(LatticeSlice { lo, hi, coord: y });
            }
        }
    };

    for &yv in &uniq_y {
        consider(yv.floor_div(scale));
        consider(yv.ceil_div(scale));
    }

    for pair in uniq_y.windows(2) {
        let y_start = y_lo.max(pair[0].ceil_div(scale) + 1);
        let y_end = y_hi.min(pair[1].floor_div(scale) - 1);
        if y_start > y_end {
            continue;
        }
        if y_end - y_start <= 2 {
            for y in y_start..=y_end {
                consider(y);
            }
            continue;
        }
        let y_mid = y_start + 1;
        let dy = denom * y_mid;
        let qy = Quad2::from_int(dy);
        let ky = Quad2::K.scale(dy);
        let left_edges =
            [(3_usize, ky - bounds[3]), (4, -ky - bounds[4]), (2, (qy - bounds[2]).mul(Quad2::INV_K)), (5, (-qy - bounds[5]).mul(Quad2::INV_K))];
        let right_edges =
            [(0_usize, bounds[0] - ky), (7, bounds[7] + ky), (1, (bounds[1] - qy).mul(Quad2::INV_K)), (6, (bounds[6] + qy).mul(Quad2::INV_K))];
        let e_l = left_edges.into_iter().max_by_key(|&(_, v)| v).map_or(3, |(idx, _)| idx);
        let e_r = right_edges.into_iter().min_by_key(|&(_, v)| v).map_or(7, |(idx, _)| idx);
        let m_lim = y_end - y_start;
        match (e_l, e_r) {
            (3, 7) => {
                let lo = -bounds[7] - Quad2::K.scale(denom * y_start);
                let hi = bounds[3] - Quad2::K.scale(denom * y_start);
                if let Some(m1) = first_hit_k(lo, hi, denom, m_lim) {
                    consider(y_start + m1);
                    if let Some(m2) = last_hit_k(lo, hi, denom, m_lim) {
                        consider(y_start + m2);
                    }
                }
            }
            (4, 0) => {
                let lo = -bounds[0] + Quad2::K.scale(denom * y_end);
                let hi = bounds[4] + Quad2::K.scale(denom * y_end);
                if let Some(m1) = first_hit_k(lo, hi, denom, m_lim) {
                    consider(y_end - m1);
                    if let Some(m2) = last_hit_k(lo, hi, denom, m_lim) {
                        consider(y_end - m2);
                    }
                }
            }
            (2, 6) => {
                let lo = -bounds[6].mul(Quad2::INV_K) - Quad2::K.scale(denom * y_start);
                let hi = bounds[2].mul(Quad2::INV_K) - Quad2::K.scale(denom * y_start);
                if let Some(m1) = first_hit_k(lo, hi, denom, m_lim) {
                    consider(y_start + m1);
                    if let Some(m2) = last_hit_k(lo, hi, denom, m_lim) {
                        consider(y_start + m2);
                    }
                }
            }
            (5, 1) => {
                let lo = -bounds[1].mul(Quad2::INV_K) + Quad2::K.scale(denom * y_end);
                let hi = bounds[5].mul(Quad2::INV_K) + Quad2::K.scale(denom * y_end);
                if let Some(m1) = first_hit_k(lo, hi, denom, m_lim) {
                    consider(y_end - m1);
                    if let Some(m2) = last_hit_k(lo, hi, denom, m_lim) {
                        consider(y_end - m2);
                    }
                }
            }
            // Any non-parallel active edge pair changes horizontal width by at least
            // 2*(sqrt(2)-1) > 0.828 per unit y, so within 2 steps of each span boundary
            // width exceeds 1 and guarantees an integer point.
            _ => {
                for y in [y_start, y_start + 1, y_start + 2, y_end - 2, y_end - 1, y_end] {
                    consider(y);
                }
            }
        }
    }

    Some((best_min?, best_max?))
}

/// Permute octilinear half-plane bounds for swapping `(x, y) -> (y, x)`.
const fn swap_xy_bounds(bounds: &[Quad2; 8]) -> [Quad2; 8] {
    [bounds[1], bounds[0], bounds[7], bounds[6], bounds[5], bounds[4], bounds[3], bounds[2]]
}

/// Transform octilinear bounds into parity-split diagonal coordinates `x = U + V + parity`,
/// `y = U - V` (`u = x + y = 2*U + parity`, `v = x - y = 2*V + parity`), scaled by `sqrt(2)` so
/// the resulting system has exact `denom = 2` octilinear half-planes `2 * (nx*U + ny*V) <= out[j]`.
fn uv_bounds(bounds: &[Quad2; 8], parity: i128) -> [Quad2; 8] {
    std::array::from_fn(|new_j| {
        let old_j = (8 - new_j) % 8;
        let nx = OCTI_NORMALS[old_j].0;
        (bounds[old_j] - nx.scale(parity)).mul(Quad2::SQRT2)
    })
}

/// Exact integer-feasible octilinear intersection using `Quad2` half-planes.
///
/// Computes exact feasible integer lattice extrema along all 8 octilinear vertex directions
/// (`±x`, `±y`, `±(x + y)`, `±(x - y)`), guaranteeing that every returned vertex is a passing
/// integer board origin and that degenerate (singleton or collinear) intersections preserve their
/// exact integer witnesses instead of rounding continuous vertices outside the feasible region.
fn intersect_octilinear(ref_x: i128, ref_y: i128, balls: &[(i128, i128, i128)]) -> Option<Vec<Point>> {
    let mut bounds = [Quad2::ZERO; 8];
    for (idx, &(rx, ry, limit)) in balls.iter().enumerate() {
        for (j, &(nx, ny)) in OCTI_NORMALS.iter().enumerate() {
            let rhs = Quad2::from_int(limit) + nx.scale(rx) + ny.scale(ry);
            if idx == 0 || rhs < bounds[j] {
                bounds[j] = rhs;
            }
        }
    }
    let (y_min, y_max) = octi_min_max_y(&bounds, 1)?;
    if y_min.coord == y_max.coord && y_min.lo == y_min.hi {
        return Some(vec![shifted_point(ref_x, ref_y, y_min.lo, y_min.coord)]);
    }

    let mut points = Vec::with_capacity(8);
    points.push(shifted_point(ref_x, ref_y, midpoint_i128(y_min.lo, y_min.hi), y_min.coord));
    points.push(shifted_point(ref_x, ref_y, midpoint_i128(y_max.lo, y_max.hi), y_max.coord));

    if let Some((x_min, x_max)) = octi_min_max_y(&swap_xy_bounds(&bounds), 1) {
        points.push(shifted_point(ref_x, ref_y, x_min.coord, midpoint_i128(x_min.lo, x_min.hi)));
        points.push(shifted_point(ref_x, ref_y, x_max.coord, midpoint_i128(x_max.lo, x_max.hi)));
    }

    let mut best_v_min: Option<(i128, Point)> = None;
    let mut best_v_max: Option<(i128, Point)> = None;
    let mut best_u_min: Option<(i128, Point)> = None;
    let mut best_u_max: Option<(i128, Point)> = None;
    for parity in [0_i128, 1] {
        let ub = uv_bounds(&bounds, parity);
        if let Some((v_lo, v_hi)) = octi_min_max_y(&ub, 2) {
            let v_min = 2 * v_lo.coord + parity;
            let v_max = 2 * v_hi.coord + parity;
            let u_mid_min = midpoint_i128(v_lo.lo, v_lo.hi);
            let u_mid_max = midpoint_i128(v_hi.lo, v_hi.hi);
            if best_v_min.is_none_or(|cur| v_min < cur.0) {
                best_v_min = Some((v_min, shifted_point(ref_x, ref_y, u_mid_min + v_lo.coord + parity, u_mid_min - v_lo.coord)));
            }
            if best_v_max.is_none_or(|cur| v_max > cur.0) {
                best_v_max = Some((v_max, shifted_point(ref_x, ref_y, u_mid_max + v_hi.coord + parity, u_mid_max - v_hi.coord)));
            }
            if let Some((u_lo, u_hi)) = octi_min_max_y(&swap_xy_bounds(&ub), 2) {
                let u_min = 2 * u_lo.coord + parity;
                let u_max = 2 * u_hi.coord + parity;
                let v_mid_min = midpoint_i128(u_lo.lo, u_lo.hi);
                let v_mid_max = midpoint_i128(u_hi.lo, u_hi.hi);
                if best_u_min.is_none_or(|cur| u_min < cur.0) {
                    best_u_min = Some((u_min, shifted_point(ref_x, ref_y, u_lo.coord + v_mid_min + parity, u_lo.coord - v_mid_min)));
                }
                if best_u_max.is_none_or(|cur| u_max > cur.0) {
                    best_u_max = Some((u_max, shifted_point(ref_x, ref_y, u_hi.coord + v_mid_max + parity, u_hi.coord - v_mid_max)));
                }
            }
        }
    }
    for (_, point) in [best_v_min, best_v_max, best_u_min, best_u_max].into_iter().flatten() {
        points.push(point);
    }
    Some(convex_hull(points))
}

/// Compute the convex feasible placement region for the footprint origin at `(rotation, side)`.
/// Independent of `pose.at`; returns `None` iff no integer board origin satisfies every constraint.
fn intersect_regions(constraints: &[ResolvedLimit], pose: Pose, metric: Metric) -> Option<Vec<Point>> {
    let first = constraints.first()?;
    let center_of = |limit: &ResolvedLimit| -> (i128, i128) {
        let offset = placed_point(Point { x_nm: 0, y_nm: 0 }, pose.rotation, pose.bottom(), limit.near_local);
        (i128::from(limit.far_position.x_nm) - i128::from(offset.x_nm), i128::from(limit.far_position.y_nm) - i128::from(offset.y_nm))
    };
    let (ref_x, ref_y) = center_of(first);
    let balls: Vec<(i128, i128, i128)> = constraints
        .iter()
        .map(|limit| {
            let (cx, cy) = center_of(limit);
            (cx - ref_x, cy - ref_y, i128::from(limit.max_length_nm))
        })
        .collect();
    match metric {
        Metric::Manhattan => intersect_manhattan(ref_x, ref_y, &balls),
        Metric::Octilinear => intersect_octilinear(ref_x, ref_y, &balls),
    }
}

/// Evaluate `constraints` at `pose` under `metric` and assemble the report.
fn evaluate_report(
    board: Uuid,
    footprint: String,
    reference: Option<String>,
    metric: Metric,
    pose: Pose,
    constraints: Resolution,
    warnings: Vec<String>,
) -> GuideReport {
    let constraints = match constraints {
        Resolution::Complete(limits) => limits,
        Resolution::Overflow => {
            return GuideReport {
                version: REPORT_VERSION,
                board,
                footprint,
                reference,
                metric,
                basis: ESTIMATED_BASIS,
                pose,
                status: GuideStatus::TooManyLimits,
                pass: false,
                min_margin_nm: None,
                region: None,
                reason: Some(format!("More than {MAX_LIMITS} pad-pair limits apply; placement was not evaluated.")),
                limits: Vec::new(),
                warnings,
            };
        }
        Resolution::Unavailable(reason) => {
            return GuideReport {
                version: REPORT_VERSION,
                board,
                footprint,
                reference,
                metric,
                basis: ESTIMATED_BASIS,
                pose,
                status: GuideStatus::Unavailable,
                pass: false,
                min_margin_nm: None,
                region: None,
                reason: Some(reason),
                limits: Vec::new(),
                warnings,
            };
        }
    };
    if constraints.is_empty() {
        return GuideReport {
            version: REPORT_VERSION,
            board,
            footprint,
            reference,
            metric,
            basis: ESTIMATED_BASIS,
            pose,
            status: GuideStatus::NoLimits,
            pass: true,
            min_margin_nm: None,
            region: None,
            reason: Some("No active maximum length limits apply to this footprint.".into()),
            limits: Vec::new(),
            warnings,
        };
    }

    let region = intersect_regions(&constraints, pose, metric);
    let mut results = Vec::with_capacity(constraints.len());
    let mut min_margin_nm: Option<i64> = None;
    let mut all_pass = true;
    for limit in constraints {
        let near_position = placed_point(pose.at, pose.rotation, pose.bottom(), limit.near_local);
        let estimated_length_nm = metric_distance_nm(near_position, limit.far_position, metric);
        let margin_nm = limit.max_length_nm.saturating_sub(estimated_length_nm);
        let pass = margin_nm >= 0;
        all_pass &= pass;
        min_margin_nm = Some(min_margin_nm.map_or(margin_nm, |current| current.min(margin_nm)));
        results.push(LimitResult {
            net: limit.net,
            net_name: limit.net_name,
            near_pad: limit.near_pad,
            near_position,
            far_footprint: limit.far_footprint,
            far_reference: limit.far_reference,
            far_pad: limit.far_pad,
            far_position: limit.far_position,
            max_length_nm: limit.max_length_nm,
            estimated_length_nm,
            margin_nm,
            pass,
        });
    }

    let (status, pass, reason) = match &region {
        None => (
            GuideStatus::Unreachable,
            false,
            Some("No placement position satisfies all maximum length limits simultaneously at this rotation and side.".into()),
        ),
        Some(_) if all_pass => (GuideStatus::Pass, true, None),
        Some(_) => (GuideStatus::Fail, false, None),
    };

    GuideReport {
        version: REPORT_VERSION,
        board,
        footprint,
        reference,
        metric,
        basis: ESTIMATED_BASIS,
        pose,
        status,
        pass,
        min_margin_nm,
        region,
        reason,
        limits: results,
        warnings,
    }
}

impl BoardView<'_> {
    /// Compute the placement length guide for `footprint` using its authored `max_length_nm`
    /// limits on this board snapshot. `pose` overrides the footprint's stored placement when
    /// previewing a drag, rotation, or side flip.
    pub fn placement_length_guide(self, footprint: &str, metric: Metric, pose: Option<Pose>) -> Result<GuideReport, CommandError> {
        let placement = self.placement(footprint).ok_or_else(|| CommandError::NotFound(format!("unknown footprint `{footprint}`")))?;
        let pose =
            pose.unwrap_or_else(|| Pose::from_placement(Point { x_nm: placement.x_nm, y_nm: placement.y_nm }, placement.rotation, placement.bottom));
        let reference = self.footprint(footprint).map(|fp| fp.reference.into_owned());
        let (constraints, warnings) = resolve_authored_limits(self.project(), self, placement, footprint);
        Ok(evaluate_report(self.target.board, footprint.to_owned(), reference, metric, pose, constraints, warnings))
    }
}

impl Session {
    /// Answer `pcb.placement_length_guide` without changing revision, history, or saved bytes.
    pub(crate) fn placement_length_guide_query(&self, params: &Value) -> Result<Value, CommandError> {
        let project = self.open_project()?;
        let board = project.resolve_board(params.get("board").and_then(Value::as_str))?;
        let view = project.board_view(board).ok_or_else(|| CommandError::Unavailable("Board unavailable.".into()))?;
        let footprint = params.get("footprint").and_then(Value::as_str).ok_or_else(|| CommandError::InvalidParams("footprint is required".into()))?;
        let placement = view.placement(footprint).ok_or_else(|| CommandError::NotFound(format!("unknown footprint `{footprint}`")))?;
        let metric = match params.get("metric").and_then(Value::as_str) {
            None => Metric::Manhattan,
            Some(text) => Metric::parse(text).ok_or_else(|| CommandError::InvalidParams("metric must be manhattan or octilinear".into()))?,
        };
        let pose = parse_pose(placement, params.get("pose"))?;
        let reference = view.footprint(footprint).map(|fp| fp.reference.into_owned());
        let (constraints, warnings) = match params.get("limits").and_then(Value::as_array) {
            Some(raw_limits) => (Resolution::Complete(resolve_explicit_limits(project, view, placement, footprint, raw_limits)?), Vec::new()),
            None => resolve_authored_limits(project, view, placement, footprint),
        };
        let report = evaluate_report(board.board, footprint.to_owned(), reference, metric, pose, constraints, warnings);
        let value = serde_json::to_value(&report).map_err(|error| CommandError::Unavailable(error.to_string()))?;
        Ok(json!({"revision": self.revision(), "placement_length_guide": value}))
    }
}

#[cfg(test)]
mod tests;
