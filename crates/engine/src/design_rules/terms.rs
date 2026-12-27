//! Object-kind and board-region scope terms: pure filters that narrow when a rule matches without
//! changing its specificity level or layer rank.
use super::{CommandError, Scope, Uuid, Value, json};
use crate::schematic::Point;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// The most rectangles one region scope term may list.
pub const MAX_SCOPE_REGIONS: usize = 64;

/// Copper object kinds a rule scope can filter to, in canonical ascending order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Track,
    Arc,
    Via,
    Pad,
    Zone,
}

impl ObjectKind {
    /// Every supported object kind in canonical order.
    pub const ALL: [Self; 5] = [Self::Track, Self::Arc, Self::Via, Self::Pad, Self::Zone];

    /// The canonical wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Arc => "arc",
            Self::Via => "via",
            Self::Pad => "pad",
            Self::Zone => "zone",
        }
    }
}

impl<'de> Deserialize<'de> for ObjectKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "track" => Ok(Self::Track),
            "arc" => Ok(Self::Arc),
            "via" => Ok(Self::Via),
            "pad" => Ok(Self::Pad),
            "zone" => Ok(Self::Zone),
            _ => Err(serde::de::Error::custom("unknown design rule object kind")),
        }
    }
}

/// Decode a point only from a JSON object, refusing positional arrays and extra fields.
pub(super) fn parse_point<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Point, D::Error> {
    super::object(deserializer)
}

/// Decode an optional point only from a JSON object, refusing explicit nulls and positional arrays.
pub(super) fn parse_optional_point<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Point>, D::Error> {
    parse_point(deserializer).map(Some)
}

/// An axis-aligned rectangle in board nanometres with inclusive edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Region {
    pub min: Point,
    pub max: Point,
}

impl Region {
    /// Canonical sort key for deduplication and stable serialization.
    fn key(&self) -> (i64, i64, i64, i64) {
        (self.min.x_nm, self.min.y_nm, self.max.x_nm, self.max.y_nm)
    }

    /// Whether `point` lies inside or on the boundary of this rectangle.
    pub fn contains(&self, point: &Point) -> bool {
        (self.min.x_nm..=self.max.x_nm).contains(&point.x_nm) && (self.min.y_nm..=self.max.y_nm).contains(&point.y_nm)
    }
}

impl Ord for Region {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Region {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<'de> Deserialize<'de> for Region {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(deserialize_with = "parse_point")]
            min: Point,
            #[serde(deserialize_with = "parse_point")]
            max: Point,
        }
        let Raw { min, max } = super::object(deserializer)?;
        Ok(Self { min, max })
    }
}

/// A kind term lists 1 to 5 distinct object kinds in canonical ascending order.
pub(super) fn validate_object_kinds(kinds: &[ObjectKind]) -> Result<(), String> {
    if kinds.is_empty() || kinds.len() > ObjectKind::ALL.len() {
        return Err("A kind scope needs 1 to 5 distinct object kinds; omit it to match every kind.".into());
    }
    if kinds.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("A kind scope must list each object kind once, in canonical order.".into());
    }
    Ok(())
}

/// A region term requires exactly one board and 1 to [`MAX_SCOPE_REGIONS`] distinct valid rectangles
/// in ascending order with `min <= max` on each axis.
pub(super) fn validate_regions(regions: &[Region], boards: Option<&[Uuid]>) -> Result<(), String> {
    if boards.is_none_or(|ids| ids.len() != 1) {
        return Err("A region scope needs exactly one board.".into());
    }
    if regions.is_empty() || regions.len() > MAX_SCOPE_REGIONS {
        return Err(format!("A region scope needs 1 to {MAX_SCOPE_REGIONS} distinct rectangles with min no greater than max."));
    }
    for region in regions {
        if !crate::wire::valid_point(&region.min)
            || !crate::wire::valid_point(&region.max)
            || region.min.x_nm > region.max.x_nm
            || region.min.y_nm > region.max.y_nm
        {
            return Err(format!("A region scope needs 1 to {MAX_SCOPE_REGIONS} distinct rectangles with min no greater than max."));
        }
    }
    if regions.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("A region scope must list each rectangle once, in ascending order.".into());
    }
    Ok(())
}

/// Schema of one object-kind string.
pub(super) fn object_kind_schema() -> Value {
    let values: Vec<_> = ObjectKind::ALL.iter().map(|kind| kind.as_str()).collect();
    json!({"type":"string","enum":values})
}

/// Schema of one axis-aligned region rectangle.
pub(super) fn region_schema() -> Value {
    json!({"type":"object","properties":{"min":crate::point_schema(),"max":crate::point_schema()},"required":["min","max"],"additionalProperties":false})
}

/// Object-kind and point filter inputs validated once per resolution query.
pub(super) struct TermContext {
    object_kind: Option<ObjectKind>,
    at: Option<Point>,
}

impl TermContext {
    pub(super) fn new(object_kind: Option<ObjectKind>, at: Option<Point>) -> Result<Self, CommandError> {
        if let Some(point) = at
            && !crate::wire::valid_point(&point)
        {
            return Err(CommandError::InvalidParams("Query point is out of range.".into()));
        }
        Ok(Self { object_kind, at })
    }

    pub(super) fn object_kind(&self) -> Option<ObjectKind> {
        self.object_kind
    }

    pub(super) fn at(&self) -> Option<Point> {
        self.at
    }

    pub(super) fn object_kind_matches(&self, scope: &Scope) -> bool {
        scope.object_kinds.as_ref().is_none_or(|kinds| self.object_kind.is_some_and(|kind| kinds.contains(&kind)))
    }

    pub(super) fn region_matches(&self, scope: &Scope) -> bool {
        scope.regions.as_ref().is_none_or(|regions| self.at.is_some_and(|point| regions.iter().any(|region| region.contains(&point))))
    }

    pub(super) fn matches(&self, scope: &Scope) -> bool {
        self.object_kind_matches(scope) && self.region_matches(scope)
    }
}
