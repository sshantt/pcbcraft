//! Board-local teardrop intent and exact represented copper for via and track junctions.

use super::{
    geometry::Contour,
    view::{BoardTarget, BoardView},
};
use crate::{
    Project,
    schematic::{MAX_CENTER_NM, Point},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

mod command;
pub mod edit;
mod junction;
mod planner;
mod regeneration;
pub(super) mod spatial;
mod width_change;
pub use command::EDIT_TEARDROPS;
pub(crate) use command::{Batch, schema, validate_edits_header};
pub(super) use junction::Taper;
pub(super) use planner::{EditPlanOutcome, EditPlanner};
pub use width_change::{Basis as WidthChangeBasis, Shape as WidthChangeShape, WidthChange};

/// Resolve `(stem_id, host_id)` if two tracks form a perpendicular same-layer T-junction.
pub fn junction_pair(a: &super::track::Track, b: &super::track::Track) -> Option<(Uuid, Uuid)> {
    if junction::is_junction(a, b) {
        Some((a.id, b.id))
    } else if junction::is_junction(b, a) {
        Some((b.id, a.id))
    } else {
        None
    }
}

/// Resolve `(narrow_id, wide_id)` if two tracks form a valid same-layer width-change joint.
pub fn width_change_pair(a: &super::track::Track, b: &super::track::Track) -> Option<(Uuid, Uuid)> {
    WidthChangeBasis::from_tracks(a, b).ok()?;
    Some(if a.width_nm < b.width_nm { (a.id, b.id) } else { (b.id, a.id) })
}

/// Error for operations that cannot consume authored teardrop copper yet.
pub(crate) const UNSUPPORTED: &str = "teardrops are unsupported by this geometry operation";
/// Default dimensions from physical contacts are unavailable until the query includes teardrops.
pub(super) const EXPLICIT_DIMENSIONS: &str = "supply explicit copper dimensions on boards with teardrops";
pub(super) use regeneration::Regeneration;
#[cfg(test)]
mod tests;

/// Requested axial extension past the attachment edge (via outer land or host track edge), before applying any cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Length {
    /// Whole percent of the attachment width (via outer diameter or host track width). Values over 100 are allowed.
    Percent(u16),
    /// Absolute extension in integer nanometres.
    Nanometres(i64),
}

/// Sizing intent; limits are not design-rule or manufacturing clearances.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameters {
    pub length: Length,
    pub max_length_nm: Option<i64>,
    /// Upper bound on the finished attachment-side chord as a whole percent of the attachment width (via outer diameter or host track width).
    pub width_pct: u16,
    pub max_width_nm: Option<i64>,
}

impl Parameters {
    /// Require positive percentages, and absolute dimensions in the board coordinate range.
    pub fn validate(self) -> Result<(), Error> {
        let valid_nm = |value| (1..=MAX_CENTER_NM).contains(&value);
        let length_valid = match self.length {
            Length::Percent(pct) => pct != 0,
            Length::Nanometres(nm) => valid_nm(nm),
        };
        if !length_valid || self.width_pct == 0 || !self.max_length_nm.is_none_or(valid_nm) || !self.max_width_nm.is_none_or(valid_nm) {
            return Err(Error::InvalidSize);
        }
        Ok(())
    }

    /// Resolve the extension and chord cap. Round positive percentages to nearest nm, ties up.
    fn for_diameter(self, diameter_nm: i64) -> (i64, i64) {
        let percent = |value| (diameter_nm * i64::from(value) + 50) / 100;
        let length = match self.length {
            Length::Percent(pct) => percent(pct),
            Length::Nanometres(nm) => nm,
        };
        (self.max_length_nm.map_or(length, |cap| length.min(cap)), percent(self.width_pct).min(self.max_width_nm.unwrap_or(MAX_CENTER_NM)))
    }
}

/// Board-local intent for a straight via teardrop. Neither coordinates nor nets are authored here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViaTeardrop {
    pub id: Uuid,
    pub board: BoardTarget,
    pub via: Uuid,
    pub track: Uuid,
    pub parameters: Parameters,
}

/// Board-owned record. The file or command supplies the containing board address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "attachment_id")]
    pub via: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "attachment_id")]
    pub host_track: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "width_change_attachment")]
    pub width_change: Option<WidthChange>,
    pub track: Uuid,
    pub parameters: Parameters,
}

/// Distinguish an omitted attachment key from an explicitly null value.
fn attachment_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
    Uuid::deserialize(input).map(Some)
}

/// Distinguish an omitted width-change attachment from an explicitly null value.
fn width_change_attachment<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<WidthChange>, D::Error> {
    WidthChange::deserialize(input).map(Some)
}

/// Disjoint attachment keys; a track UUID and a via UUID cannot alias a site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Site {
    Via(Uuid, Uuid),
    Junction(Uuid, Uuid),
    WidthChange(Uuid, Uuid),
}

/// An authored record qualified for one physical board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Intent {
    pub board: BoardTarget,
    pub record: Record,
}

/// Checked, disposable copper. Consumers use this same contour for distance and output.
#[derive(Clone, Debug)]
pub struct Derived {
    pub layer: Uuid,
    pub contour: Contour,
}

impl PartialEq for Derived {
    /// Both supported teardrop contours have zero radius; their boundary is their copper.
    fn eq(&self, other: &Self) -> bool {
        self.layer == other.layer && self.contour.vertices() == other.contour.vertices()
    }
}

impl Eq for Derived {}

impl From<ViaTeardrop> for Intent {
    /// Adapt the straight-via construction to the shared edit path.
    fn from(intent: ViaTeardrop) -> Self {
        Record::from(intent).on(intent.board)
    }
}

impl Record {
    /// Qualify the board-local record for use against one board view.
    pub fn on(self, board: BoardTarget) -> Intent {
        Intent { board, record: self }
    }

    /// Require exactly one connector, distinct from both the stem and the record ID.
    pub(crate) fn site(self) -> Result<Site, Error> {
        let other = self.via.or(self.host_track).or(self.width_change.map(|taper| taper.other_track)).ok_or(Error::InvalidIdentity)?;
        let kinds = usize::from(self.via.is_some()) + usize::from(self.host_track.is_some()) + usize::from(self.width_change.is_some());
        if kinds != 1 || [self.id, self.track, other].iter().any(Uuid::is_nil) || self.id == self.track || self.id == other || self.track == other {
            return Err(Error::InvalidIdentity);
        }
        Ok(if self.via.is_some() {
            Site::Via(other, self.track)
        } else if self.host_track.is_some() {
            Site::Junction(other, self.track)
        } else {
            Site::WidthChange(other.min(self.track), other.max(self.track))
        })
    }

    /// Look up both source tracks without assuming which is currently wider.
    pub(super) fn width_change_tracks(self, board: BoardView<'_>) -> Result<(&super::track::Track, &super::track::Track), Error> {
        let taper = self.width_change.ok_or(Error::InvalidIdentity)?;
        let find = |id| {
            let tracks = board.tracks();
            tracks.binary_search_by_key(&id, |track| track.id).ok().and_then(|index| tracks.get(index)).ok_or(Error::MissingTrack)
        };
        Ok((find(self.track)?, find(taper.other_track)?))
    }

    /// Tell reports and inspectors when fixed copper no longer follows the edited joint.
    pub fn width_change_is_stale(self, board: BoardView<'_>) -> bool {
        self.width_change
            .and_then(|taper| taper.fixed)
            .is_some_and(|fixed| self.width_change_tracks(board).and_then(|(a, b)| WidthChangeBasis::from_tracks(a, b)) != Ok(fixed))
    }
}

impl From<ViaTeardrop> for Record {
    /// Keep only authored data; the containing board supplies ownership.
    fn from(intent: ViaTeardrop) -> Self {
        Self { id: intent.id, via: Some(intent.via), host_track: None, width_change: None, track: intent.track, parameters: intent.parameters }
    }
}

impl Intent {
    /// Resolve either attachment on the addressed snapshot and derive the output boundary.
    pub fn derive(self, board: BoardView<'_>) -> Result<Derived, Error> {
        if self.board != board.target {
            return Err(Error::WrongBoard);
        }
        match self.record.site()? {
            Site::Via(via, track) => {
                let shape = ViaTeardrop { id: self.record.id, board: self.board, via, track, parameters: self.record.parameters }.derive(board)?;
                Ok(Derived { layer: shape.layer, contour: Contour::straight_teardrop(shape.vertices) })
            }
            Site::Junction(host, stem) => {
                #[cfg(test)]
                DERIVE_CALLS.with(|count| count.set(count.get().saturating_add(1)));
                self.record.parameters.validate()?;
                let board = board.project().board_view(self.board).ok_or(Error::WrongBoard)?;
                let tracks = board.tracks();
                let resolve =
                    |id| tracks.binary_search_by_key(&id, |track| track.id).ok().and_then(|index| tracks.get(index)).ok_or(Error::MissingTrack);
                let (host, stem) = (resolve(host)?, resolve(stem)?);
                let taper = junction::derive(stem, host, self.record.parameters)?;
                Ok(Derived { layer: stem.layer, contour: Contour::taper(Arc::new(taper)) })
            }
            Site::WidthChange(..) => {
                #[cfg(test)]
                DERIVE_CALLS.with(|count| count.set(count.get().saturating_add(1)));
                let board = board.project().board_view(self.board).ok_or(Error::WrongBoard)?;
                let (a, b) = self.record.width_change_tracks(board)?;
                let width = self.record.width_change.ok_or(Error::InvalidIdentity)?;
                let Length::Nanometres(length_nm) = self.record.parameters.length else { return Err(Error::InvalidSize) };
                if a.layer != b.layer
                    || self.record.parameters.width_pct != 100
                    || self.record.parameters.max_width_nm.is_some()
                    || self.record.parameters.max_length_nm.is_some()
                {
                    return Err(Error::InvalidSize);
                }
                let basis = match width.fixed {
                    Some(basis) if basis.layer == a.layer => basis,
                    Some(_) => return Err(Error::InvalidSize),
                    None => WidthChangeBasis::from_tracks(a, b)?,
                };
                let taper = basis.derive(length_nm, width.shape)?;
                Ok(Derived { layer: a.layer, contour: Contour::taper(Arc::new(taper)) })
            }
        }
    }
}

impl<'a> BoardView<'a> {
    /// Authored teardrop intent in stable UUID order, without derived polygons.
    pub fn teardrops(self) -> &'a [Record] {
        &self.project().board.teardrops
    }
}

/// Require a configured board and refuse over-cap, unsorted, duplicate, dangling or unrepresentable records.
pub(crate) fn validate(project: &Project) -> Result<(), String> {
    let records = &project.board.teardrops;
    if records.is_empty() {
        return Ok(());
    }
    if records.len() > edit::MAX_INTENTS || records.windows(2).any(|pair| pair[0].id >= pair[1].id) {
        return Err("too many or non-unique teardrop identities".into());
    }
    if !project.board.arcs.is_empty() {
        return Err("teardrop checking does not support boards with circular copper arcs".into());
    }
    let board = project.board_target().and_then(|target| project.board_view(target)).ok_or("teardrops require a physical board")?;
    if board.setup().is_none() {
        return Err("teardrops require a copper board setup".into());
    }
    let occupied: BTreeSet<_> = board.tracks().iter().map(|track| track.id).chain(board.vias().iter().map(|via| via.id)).collect();
    let mut sites = BTreeSet::new();
    if records.iter().filter(|record| record.host_track.is_some()).take(edit::MAX_JUNCTIONS + 1).count() > edit::MAX_JUNCTIONS {
        return Err("too many curved T-junction teardrops".into());
    }
    for record in records {
        let site = record.site().map_err(|error| format!("invalid teardrop {}: {error:?}", record.id))?;
        if occupied.contains(&record.id) || !sites.insert(site) {
            return Err("duplicate teardrop attachment or copper identity".into());
        }
        record.on(board.target).derive(board).map_err(|error| format!("invalid teardrop {}: {error:?}", record.id))?;
    }
    Ok(())
}

/// A disposable copper outline for one board view, not a second authored copper item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StraightCopper {
    pub board: BoardTarget,
    pub source: Uuid,
    pub layer: Uuid,
    /// A strictly convex, clockwise quad in board coordinates (Y down), with no repeated close point.
    /// Recompute from the current view rather than reusing these vertices after an edit.
    pub vertices: [Point; 4],
}

/// Reasons a local teardrop record or its contour (via or T-junction) could not be constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    InvalidSize,
    InvalidIdentity,
    WrongBoard,
    MissingTrack,
    MissingVia,
    NotCentered,
    NotJunction,
    NotWidthChange,
    AngleTooLarge,
    TeardropPresent,
    Locked,
    TrackTooShort,
    NoTaper,
    WidthLimit,
    UnrepresentableContour,
}

#[cfg(test)]
thread_local! {
    static DERIVE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Return and reset the current test thread's teardrop derivation count.
#[cfg(test)]
pub(crate) fn take_derive_calls() -> usize {
    DERIVE_CALLS.with(|count| count.replace(0))
}

impl ViaTeardrop {
    /// Resolve both source objects on the addressed immutable board. The view and its
    /// backing project must both identify that board. This only constructs an outline;
    /// it does not check clearance, fit to other objects, or change state.
    pub fn derive(self, board: BoardView<'_>) -> Result<StraightCopper, Error> {
        #[cfg(test)]
        DERIVE_CALLS.with(|count| count.set(count.get().saturating_add(1)));
        self.parameters.validate()?;
        if self.id.is_nil() || self.track.is_nil() || self.via.is_nil() || self.id == self.track || self.id == self.via || self.track == self.via {
            return Err(Error::InvalidIdentity);
        }
        if self.board != board.target {
            return Err(Error::WrongBoard);
        }
        let board = board.project().board_view(self.board).ok_or(Error::WrongBoard)?;
        let tracks = board.tracks();
        let vias = board.vias();
        let track = &tracks[tracks.binary_search_by_key(&self.track, |track| track.id).map_err(|_| Error::MissingTrack)?];
        let via = &vias[vias.binary_search_by_key(&self.via, |via| via.id).map_err(|_| Error::MissingVia)?];
        let outer = if track.start == via.at {
            track.end
        } else if track.end == via.at {
            track.start
        } else {
            return Err(Error::NotCentered);
        };
        let (extension, width_cap) = self.parameters.for_diameter(via.diameter_nm);
        let vertices = tangent_quad(via.at, outer, via.diameter_nm, track.width_nm, extension, width_cap)?;
        Ok(StraightCopper { board: self.board, source: self.id, layer: track.layer, vertices })
    }
}

/// Join each track-side corner to the same-side tangent on the circular land.
/// Use the via center as origin, +X along the track and +Y clockwise from the track.
/// Projection rounds each board coordinate to nearest nm, ties away from zero.
fn tangent_quad(
    center: Point,
    outer: Point,
    diameter_nm: i64,
    track_width_nm: i64,
    extension_nm: i64,
    width_cap_nm: i64,
) -> Result<[Point; 4], Error> {
    let r = diameter_nm as f64 / 2.;
    let h = track_width_nm as f64 / 2.;
    if h >= r {
        return Err(Error::NoTaper);
    }
    let track_len2 = distance_squared(center, outer);
    let twice_x = i128::from(diameter_nm) + 2 * i128::from(extension_nm);
    if twice_x.pow(2) > 4 * track_len2 {
        return Err(Error::TrackTooShort);
    }
    let x = twice_x as f64 / 2.;
    // For corner B=(x,h), a tangent point T satisfies |T|=r and B·T=r².
    // Choose the outer solution using the perpendicular J B=(-h,x).
    let d2 = x * x + h * h;
    let along = r * r / d2;
    let across = r * (d2 - r * r).sqrt() / d2;
    let (tx, ty) = (along * x - across * h, along * h + across * x);
    let track_len = (track_len2 as f64).sqrt();
    let (ux, uy) = ((outer.x_nm - center.x_nm) as f64 / track_len, (outer.y_nm - center.y_nm) as f64 / track_len);
    let vertices = [(tx, -ty), (x, -h), (x, h), (tx, ty)].map(|(a, b)| Point {
        x_nm: (center.x_nm as f64 + (a * ux - b * uy)).round() as i64,
        y_nm: (center.y_nm as f64 + (a * uy + b * ux)).round() as i64,
    });
    if !representable_quad(vertices) {
        return Err(Error::UnrepresentableContour);
    }
    let chord_len2 = distance_squared(vertices[0], vertices[3]);
    if chord_len2 <= distance_squared(vertices[1], vertices[2]) {
        return Err(Error::NoTaper);
    }
    if chord_len2 > i128::from(width_cap_nm).pow(2) {
        return Err(Error::WidthLimit);
    }
    Ok(vertices)
}

/// Squared distance of bounded board points; keep the endpoint and cap tests in integer nm.
fn distance_squared(a: Point, b: Point) -> i128 {
    i128::from(b.x_nm - a.x_nm).pow(2) + i128::from(b.y_nm - a.y_nm).pow(2)
}

/// Reject a rounded vertex beyond board bounds, or any collapsed or reversed turn.
fn representable_quad(vertices: [Point; 4]) -> bool {
    vertices.iter().all(crate::wire::valid_point)
        && (0..4).all(|index| {
            let (a, b, c) = (vertices[index], vertices[(index + 1) % 4], vertices[(index + 2) % 4]);
            i128::from(b.x_nm - a.x_nm) * i128::from(c.y_nm - b.y_nm) > i128::from(b.y_nm - a.y_nm) * i128::from(c.x_nm - b.x_nm)
        })
}
