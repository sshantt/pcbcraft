//! Width-change tapers on pairs of straight, end-connected tracks.

use super::{Error, junction::Taper};
use crate::{
    board::track::Track,
    schematic::{MAX_CENTER_NM, Point},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The longitudinal profile of the added copper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    #[default]
    Straight,
    Curved,
}

/// Second source and shape of a width-change intent. A fixed basis is used when
/// auto-regeneration is disabled; it holds input dimensions, never polygon vertices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WidthChange {
    pub other_track: Uuid,
    pub shape: Shape,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "fixed_basis")]
    pub fixed: Option<Basis>,
}

/// Distinguish an omitted fixed basis from an explicitly null value.
fn fixed_basis<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Basis>, D::Error> {
    Basis::deserialize(input).map(Some)
}

/// Geometry inputs used to rederive retained copper without following a moving joint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Basis {
    pub layer: Uuid,
    pub joint: Point,
    pub narrow_end: Point,
    pub narrow_nm: i64,
    pub wide_nm: i64,
}

impl Basis {
    /// Require exactly one shared endpoint, compatible layers, distinct widths and at most 10° of bending.
    pub(super) fn from_tracks(a: &Track, b: &Track) -> Result<Self, Error> {
        if a.id == b.id || a.layer != b.layer || a.start == a.end || b.start == b.end {
            return Err(Error::NotWidthChange);
        }
        let joint = match (a.start == b.start || a.start == b.end, a.end == b.start || a.end == b.end) {
            (true, false) => a.start,
            (false, true) => a.end,
            _ => return Err(Error::NotWidthChange),
        };
        let far = |t: &Track| if t.start == joint { t.end } else { t.start };
        let (narrow, wide) = if a.width_nm < b.width_nm { (a, b) } else { (b, a) };
        if narrow.width_nm >= wide.width_nm {
            return Err(Error::NoTaper);
        }
        let (nx, ny) = delta(joint, far(narrow));
        let (wx, wy) = delta(joint, far(wide));
        let dot = nx * wx + ny * wy;
        let cross = nx * wy - ny * wx;
        if dot >= 0.0 || cross.abs() > -dot * 10_f64.to_radians().tan() {
            return Err(Error::AngleTooLarge);
        }
        Ok(Self { layer: a.layer, joint, narrow_end: far(narrow), narrow_nm: narrow.width_nm, wide_nm: wide.width_nm })
    }

    /// The default uses three times the width difference, with a 0.1 mm minimum.
    pub(super) fn default_length(self) -> i64 {
        self.wide_nm.saturating_sub(self.narrow_nm).saturating_mul(3).max(100_000).min(MAX_CENTER_NM)
    }

    /// Derive a clockwise profile toward the narrow track. Chorded curved profiles
    /// and straight profiles both feed the same contour and rule paths.
    pub(super) fn derive(self, length_nm: i64, shape: Shape) -> Result<Taper, Error> {
        let valid_width = |w| (crate::board::track::MIN_WIDTH_NM..=crate::board::track::MAX_WIDTH_NM).contains(&w);
        if self.layer.is_nil()
            || !valid_width(self.narrow_nm)
            || !valid_width(self.wide_nm)
            || self.narrow_nm >= self.wide_nm
            || !(1..=MAX_CENTER_NM).contains(&length_nm)
            || !crate::wire::valid_point(&self.joint)
            || !crate::wire::valid_point(&self.narrow_end)
        {
            return Err(Error::InvalidSize);
        }
        let (dx, dy) = delta(self.joint, self.narrow_end);
        let extent = dx.hypot(dy);
        if extent < length_nm as f64 {
            return Err(Error::TrackTooShort);
        }
        let (ux, uy) = (dx / extent, dy / extent);
        let steps = match shape {
            Shape::Straight => 1,
            Shape::Curved => 8,
        };
        let mut sections = Vec::with_capacity(steps + 1);
        for step in 0..=steps {
            let t = step as f64 / steps as f64;
            let distance = length_nm as f64 * t;
            let flare = match shape {
                Shape::Straight => 1.0 - t,
                Shape::Curved => (1.0 - t).powi(2),
            };
            let half_width = (self.narrow_nm as f64 + (self.wide_nm - self.narrow_nm) as f64 * flare) / 2.0;
            let at = |side: f64| Point {
                x_nm: (self.joint.x_nm as f64 + distance * ux - side * half_width * uy).round() as i64,
                y_nm: (self.joint.y_nm as f64 + distance * uy + side * half_width * ux).round() as i64,
            };
            sections.push([at(-1.0), at(1.0)]);
        }
        Taper::from_sections(&sections)
    }
}

/// Convert bounded coordinate deltas without subtracting already rounded floats.
fn delta(from: Point, to: Point) -> (f64, f64) {
    ((to.x_nm - from.x_nm) as f64, (to.y_nm - from.y_nm) as f64)
}
