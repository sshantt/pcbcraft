//! Authored footprint and pad process intent, resolved independently for each pad.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

use super::{
    definition::{CopperBinding, MAX_OFFSET_NM, PadShape, RectPad},
    padstack::{CopperSelector, LandGeometry, LayerFeature, OffsetLand},
    view::BoardView,
    zones,
};
use crate::{CommandError, Session};

/// Set or clear the board-level solder-mask and solder-paste expansion defaults.
pub const SET_APERTURE_RULES: &str = "pcb.set_aperture_rules";

/// Board-level solder-mask and solder-paste expansion defaults applied to pads that inherit
/// ("from rule") rather than declare an explicit per-pad or per-footprint margin or ratio.
/// An explicit `0` on a pad or footprint overrides these defaults to exact copper-sized openings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BoardApertureRules {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub mask_margin_nm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub paste_margin_nm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub paste_ratio_ppm: Option<i32>,
}

impl BoardApertureRules {
    /// Require nonempty, bounded board-level aperture defaults when authored.
    pub fn valid(self) -> bool {
        self != Self::default()
            && [self.mask_margin_nm, self.paste_margin_nm]
                .into_iter()
                .flatten()
                .all(|value| (-MAX_OFFSET_NM..=MAX_OFFSET_NM).contains(&i64::from(value)))
            && self.paste_ratio_ppm.is_none_or(|value| (-1_000_000..=1_000_000).contains(&value))
    }

    /// Project the board-level aperture defaults into the shared inheritance chain.
    pub fn as_process(self) -> Process {
        Process {
            mask_margin_nm: self.mask_margin_nm,
            paste_margin_nm: self.paste_margin_nm,
            paste_ratio_ppm: self.paste_ratio_ppm,
            ..Process::default()
        }
    }

    /// Closed JSON Schema for the `rules` parameter of [`SET_APERTURE_RULES`].
    pub fn schema() -> Value {
        json!({
            "anyOf": [
                {"type": "null"},
                {
                    "type": "object",
                    "additionalProperties": false,
                    "minProperties": 1,
                    "properties": {
                        "mask_margin_nm": {"type": "integer", "minimum": -MAX_OFFSET_NM, "maximum": MAX_OFFSET_NM},
                        "paste_margin_nm": {"type": "integer", "minimum": -MAX_OFFSET_NM, "maximum": MAX_OFFSET_NM},
                        "paste_ratio_ppm": {"type": "integer", "minimum": -1_000_000, "maximum": 1_000_000}
                    }
                }
            ]
        })
    }

    /// Validate a JSON `rules` parameter: either `null` or a valid nonempty rules object.
    pub(crate) fn valid_param(value: &Value) -> bool {
        serde_json::from_value::<Option<Self>>(value.clone()).is_ok_and(|rules| rules.is_none_or(Self::valid))
    }
}

impl BoardView<'_> {
    /// The authored board-level solder-mask and solder-paste defaults, or `None` when built-in 0 nm applies.
    pub fn aperture_rules(self) -> Option<BoardApertureRules> {
        self.project().board.aperture_rules
    }
}

impl Session {
    /// Set or clear board-level solder-mask and solder-paste expansion rules in one undoable edit.
    pub(crate) fn set_aperture_rules(&mut self, params: &Value) -> Result<(), CommandError> {
        self.check_revision(params)?;
        let project = self.open_project()?;
        let rules = serde_json::from_value::<Option<BoardApertureRules>>(params["rules"].clone())
            .map_err(|error| CommandError::InvalidParams(error.to_string()))?;
        if let Some(rules) = rules
            && !rules.valid()
        {
            return Err(CommandError::InvalidParams("aperture rules must set at least one bounded mask or paste setting".into()));
        }
        if project.board.aperture_rules == rules {
            return Ok(());
        }
        let mut next = project.clone();
        let board = Arc::make_mut(&mut next.board);
        board.aperture_rules = rules;
        super::padstack::validate_board(board).map_err(CommandError::InvalidParams)?;
        self.change(next)
    }
}

/// Non-aperture (zone and copper-clearance) fields of [`Process`], kept pinned on placed pads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ZoneSettings {
    clearance_nm: Option<i64>,
    zone_connection: Option<Connection>,
    thermal_gap_nm: Option<i64>,
    thermal_spoke_width_nm: Option<i64>,
    thermal_spoke_angle_mdeg: Option<u32>,
}

/// Optional manufacturing and zone overrides for a footprint or one physical pad.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub clearance_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub mask_margin_nm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub paste_margin_nm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub paste_ratio_ppm: Option<i32>,
    /// Optional mounting-face solder-mask expansion override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub mounting_mask_margin_nm: Option<i32>,
    /// Optional opposite-face solder-mask expansion override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub opposite_mask_margin_nm: Option<i32>,
    /// Optional mounting-face solder-paste expansion override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub mounting_paste_margin_nm: Option<i32>,
    /// Optional opposite-face solder-paste expansion override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub opposite_paste_margin_nm: Option<i32>,
    /// Optional mounting-face solder-paste ratio override in parts per million.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub mounting_paste_ratio_ppm: Option<i32>,
    /// Optional opposite-face solder-paste ratio override in parts per million.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub opposite_paste_ratio_ppm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub zone_connection: Option<Connection>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub thermal_gap_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub thermal_spoke_width_nm: Option<i64>,
    /// Pad-relative orientation before the footprint is placed, in millidegrees.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::persistence::present")]
    pub thermal_spoke_angle_mdeg: Option<u32>,
}

/// A connection mode independent from the layer a pad is placed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Connection {
    Solid,
    Thermal,
    None,
    ThermalThroughHole,
}

impl Process {
    /// Check that every present process field is within native bounds (allowing an empty record
    /// when a board-local pad override intentionally clears a footprint pad's mask/paste process).
    pub(super) fn bounds_valid(self) -> bool {
        self.thermal_spoke_angle_mdeg.is_none_or(|angle| angle < 360_000)
            && self.clearance_nm.is_none_or(|value| (0..=MAX_OFFSET_NM).contains(&value))
            && [
                self.mask_margin_nm,
                self.paste_margin_nm,
                self.mounting_mask_margin_nm,
                self.opposite_mask_margin_nm,
                self.mounting_paste_margin_nm,
                self.opposite_paste_margin_nm,
            ]
            .into_iter()
            .flatten()
            .all(|value| (-MAX_OFFSET_NM..=MAX_OFFSET_NM).contains(&i64::from(value)))
            && [self.paste_ratio_ppm, self.mounting_paste_ratio_ppm, self.opposite_paste_ratio_ppm]
                .into_iter()
                .flatten()
                .all(|value| (-1_000_000..=1_000_000).contains(&value))
            && [self.thermal_gap_nm, self.thermal_spoke_width_nm].into_iter().flatten().all(|value| (1..=MAX_OFFSET_NM).contains(&value))
    }

    /// Require nonempty, bounded overrides before storing process intent on a footprint definition.
    pub(super) fn valid(self) -> bool {
        self != Self::default() && self.bounds_valid()
    }

    /// The zone and copper-clearance fields that remain governed by the footprint definition.
    pub(super) fn zone_settings(self) -> ZoneSettings {
        ZoneSettings {
            clearance_nm: self.clearance_nm,
            zone_connection: self.zone_connection,
            thermal_gap_nm: self.thermal_gap_nm,
            thermal_spoke_width_nm: self.thermal_spoke_width_nm,
            thermal_spoke_angle_mdeg: self.thermal_spoke_angle_mdeg,
        }
    }

    /// Resolve one face's authored solder-mask expansion override, falling back to the shared margin.
    pub fn side_mask_margin_nm(self, mounting: bool) -> Option<i32> {
        if mounting { self.mounting_mask_margin_nm } else { self.opposite_mask_margin_nm }.or(self.mask_margin_nm)
    }

    /// Resolve one face's authored solder-paste expansion override, falling back to the shared margin.
    pub fn side_paste_margin_nm(self, mounting: bool) -> Option<i32> {
        if mounting { self.mounting_paste_margin_nm } else { self.opposite_paste_margin_nm }.or(self.paste_margin_nm)
    }

    /// Resolve one face's authored solder-paste ratio override, falling back to the shared ratio.
    pub fn side_paste_ratio_ppm(self, mounting: bool) -> Option<i32> {
        if mounting { self.mounting_paste_ratio_ppm } else { self.opposite_paste_ratio_ppm }.or(self.paste_ratio_ppm)
    }

    /// An explicit pad value wins independently for each setting, preserving per-side overrides.
    pub fn inherit(self, footprint: Self) -> Self {
        let (mask_margin_nm, mounting_mask_margin_nm, opposite_mask_margin_nm) = inherit_pair(
            self.mask_margin_nm,
            self.mounting_mask_margin_nm,
            self.opposite_mask_margin_nm,
            footprint.mask_margin_nm,
            footprint.mounting_mask_margin_nm,
            footprint.opposite_mask_margin_nm,
        );
        let (paste_margin_nm, mounting_paste_margin_nm, opposite_paste_margin_nm) = inherit_pair(
            self.paste_margin_nm,
            self.mounting_paste_margin_nm,
            self.opposite_paste_margin_nm,
            footprint.paste_margin_nm,
            footprint.mounting_paste_margin_nm,
            footprint.opposite_paste_margin_nm,
        );
        let (paste_ratio_ppm, mounting_paste_ratio_ppm, opposite_paste_ratio_ppm) = inherit_pair(
            self.paste_ratio_ppm,
            self.mounting_paste_ratio_ppm,
            self.opposite_paste_ratio_ppm,
            footprint.paste_ratio_ppm,
            footprint.mounting_paste_ratio_ppm,
            footprint.opposite_paste_ratio_ppm,
        );
        Self {
            clearance_nm: self.clearance_nm.or(footprint.clearance_nm),
            mask_margin_nm,
            paste_margin_nm,
            paste_ratio_ppm,
            mounting_mask_margin_nm,
            opposite_mask_margin_nm,
            mounting_paste_margin_nm,
            opposite_paste_margin_nm,
            mounting_paste_ratio_ppm,
            opposite_paste_ratio_ppm,
            zone_connection: self.zone_connection.or(footprint.zone_connection),
            thermal_gap_nm: self.thermal_gap_nm.or(footprint.thermal_gap_nm),
            thermal_spoke_width_nm: self.thermal_spoke_width_nm.or(footprint.thermal_spoke_width_nm),
            thermal_spoke_angle_mdeg: self.thermal_spoke_angle_mdeg.or(footprint.thermal_spoke_angle_mdeg),
        }
    }

    /// Resolve the exact policy for a pad in a zone after footprint inheritance.
    pub(super) fn resolve(self, zone: &zones::Options, through_hole: bool) -> (zones::Connection, i64, i64) {
        let connection = match self.zone_connection {
            Some(Connection::Solid) => zones::Connection::Solid,
            Some(Connection::Thermal) => zones::Connection::Thermal,
            Some(Connection::None) => zones::Connection::None,
            Some(Connection::ThermalThroughHole) if through_hole => zones::Connection::Thermal,
            Some(Connection::ThermalThroughHole) => zones::Connection::Solid,
            None => zone.connection,
        };
        (connection, self.thermal_gap_nm.unwrap_or(zone.thermal_gap_nm), self.thermal_spoke_width_nm.unwrap_or(zone.spoke_width_nm))
    }

    /// Whether any inherited manufactured opening needs a nonzero offset on either face.
    pub fn offsets_apertures(self) -> bool {
        [true, false].into_iter().any(|mounting| {
            self.side_mask_margin_nm(mounting).unwrap_or(0) != 0
                || self.side_paste_margin_nm(mounting).unwrap_or(0) != 0
                || self.side_paste_ratio_ppm(mounting).unwrap_or(0) != 0
        })
    }

    /// Resolve an affected inherited face in footprint coordinates. Explicit apertures and
    /// separate paste openings outrank the process defaults. The nested option distinguishes
    /// inherited behavior from an opening that an offset closes.
    pub fn derived_aperture(self, pad: &RectPad, mounting: bool, paste: bool) -> Result<Option<Option<OffsetLand>>, &'static str> {
        let (margin, ratio) = if paste {
            (self.side_paste_margin_nm(mounting).unwrap_or(0), f64::from(self.side_paste_ratio_ppm(mounting).unwrap_or(0)) / 1_000_000.)
        } else {
            (self.side_mask_margin_nm(mounting).unwrap_or(0), 0.)
        };
        if (margin == 0 && ratio == 0.) || paste && pad.copper == CopperBinding::AllCopper || !mounting && pad.copper == CopperBinding::ComponentSide
        {
            return Ok(None);
        }
        let side = if mounting { CopperSelector::Mounting } else { CopperSelector::Opposite };
        let mut land = OffsetLand {
            geometry: if mounting { pad.land() } else { pad.opposite_copper.clone().unwrap_or_else(|| pad.land()) },
            offset: crate::schematic::Point { x_nm: 0, y_nm: 0 },
        };
        if let Some(stack) = &pad.pad_stack {
            let aperture = match (mounting, paste) {
                (true, false) => &stack.mounting_mask,
                (false, false) => &stack.opposite_mask,
                (true, true) => &stack.mounting_paste,
                (false, true) => &stack.opposite_paste,
            };
            // Separate paste openings are explicit, so process paste offsets leave them unchanged.
            if aperture.is_some() || paste && !stack.paste_openings(mounting).is_empty() {
                return Ok(None);
            }
            if let Some(entry) = stack.copper.iter().find(|entry| entry.layer == side) {
                match &entry.feature {
                    LayerFeature::Omitted => return Ok(None),
                    LayerFeature::Shape { land: explicit } => land = explicit.clone(),
                }
            }
        }
        Ok(Some(offset_aperture(land.geometry, i64::from(margin), ratio)?.map(|geometry| OffsetLand { geometry, offset: land.offset })))
    }

    /// Check inherited openings in the same physical coordinate frame as the pad stack.
    pub(crate) fn validate_apertures(self, pad: &RectPad) -> Result<(), &'static str> {
        if self.offsets_apertures() {
            for (mounting, paste) in [(true, false), (false, false), (true, true), (false, true)] {
                self.derived_aperture(pad, mounting, paste)?;
            }
        }
        Ok(())
    }
}

/// Associatively merge a shared/mounting/opposite setting across two inheritance levels.
fn inherit_pair(
    self_shared: Option<i32>,
    self_mounting: Option<i32>,
    self_opposite: Option<i32>,
    fallback_shared: Option<i32>,
    fallback_mounting: Option<i32>,
    fallback_opposite: Option<i32>,
) -> (Option<i32>, Option<i32>, Option<i32>) {
    if self_mounting.is_none() && self_opposite.is_none() && fallback_mounting.is_none() && fallback_opposite.is_none() {
        return (self_shared.or(fallback_shared), None, None);
    }
    let mounting = self_mounting.or(self_shared).or(fallback_mounting).or(fallback_shared);
    let opposite = self_opposite.or(self_shared).or(fallback_opposite).or(fallback_shared);
    if mounting == opposite { (mounting, None, None) } else { (None, mounting, opposite) }
}

/// Index only pads with authored process intent so ordinary copper objects stay cheap to prepare.
pub(super) fn projected(view: BoardView<'_>, includes: impl Fn(Process) -> bool + Copy) -> BTreeMap<String, (Process, bool)> {
    let board = &view.project().board;
    if !board
        .definitions
        .values()
        .any(|definition| definition.process.is_some_and(includes) || definition.pads.iter().any(|pad| pad.process.is_some_and(includes)))
    {
        return BTreeMap::new();
    }
    board
        .footprints()
        .iter()
        .filter_map(|footprint| Some((footprint, board.definition_for(footprint)?)))
        .flat_map(|(footprint, definition)| {
            definition.pads.iter().filter_map(move |default_pad| {
                let mut process = default_pad.process.unwrap_or_default().inherit(definition.process.unwrap_or_default());
                (process != Process::default() && includes(process)).then(|| {
                    let pad = footprint.pad_overrides.get(&default_pad.number).unwrap_or(default_pad);
                    process.thermal_spoke_angle_mdeg = process.thermal_spoke_angle_mdeg.map(|angle| {
                        let local = i32::from(pad.rotation) * 1000 + angle as i32;
                        let local = if footprint.bottom { -local } else { local };
                        (i32::from(footprint.rotation) * 1000 + local).rem_euclid(90_000) as u32
                    });
                    (format!("footprint-{}:{}", footprint.id, pad.number), (process, pad.drill_nm.is_some() || pad.plated_slot.is_some()))
                })
            })
        })
        .collect()
}

/// Offset the shape of an existing physical opening in its local coordinate frame.
pub(crate) fn offset_aperture(mut geometry: LandGeometry, margin: i64, ratio: f64) -> Result<Option<LandGeometry>, &'static str> {
    if let Some(offset_nm) = geometry.shape.analytic_offset_mut() {
        let delta = edge_delta(geometry.width_nm, margin, ratio)?;
        if delta != 0 {
            *offset_nm = offset_nm
                .checked_add(delta)
                .filter(|offset| (-MAX_OFFSET_NM..=MAX_OFFSET_NM).contains(offset))
                .ok_or("opening exceeds native pad limits")?;
            let material = geometry
                .shape
                .analytic_material([geometry.width_nm, geometry.height_nm])
                .map_err(|_| "opening cannot be offset at native precision")?;
            if material.is_empty() {
                return Ok(None);
            }
        }
        return Ok(Some(geometry));
    }
    if ratio != 0. && geometry.shape.is_polygon() {
        return Err("relative paste clearance on a custom polygon cannot be represented exactly");
    }
    let dx = edge_delta(geometry.width_nm, margin, ratio)?;
    let dy = edge_delta(geometry.height_nm, margin, ratio)?;
    if dx == 0 && dy == 0 {
        return Ok(Some(geometry));
    }
    if geometry.shape.needs_concave_format() {
        return Err("a nonzero clearance on a concave pad opening cannot be represented exactly");
    }
    let old_min = geometry.width_nm.min(geometry.height_nm);
    geometry.width_nm += 2 * dx;
    geometry.height_nm += 2 * dy;
    if geometry.width_nm <= 0 || geometry.height_nm <= 0 {
        return if geometry.shape.is_polygon() { Err("polygon erosion cannot be represented exactly") } else { Ok(None) };
    }
    if geometry.width_nm.max(geometry.height_nm) > MAX_OFFSET_NM {
        return Err("opening exceeds native pad dimensions");
    }
    match &mut geometry.shape {
        PadShape::Rectangle | PadShape::RoundedRectangle => {
            let new_min = geometry.width_nm.min(geometry.height_nm);
            geometry.corner_radius_nm = corner_radius(geometry.corner_radius_nm, [dx, dy], old_min, new_min);
            geometry.shape = if geometry.corner_radius_nm == 0 { PadShape::Rectangle } else { PadShape::RoundedRectangle };
        }
        PadShape::Polygon { stroke_nm, .. } => {
            *stroke_nm += 2 * dx;
            if *stroke_nm < 0 {
                return Err("polygon erosion past its stroke cannot be represented exactly");
            }
            if *stroke_nm > MAX_OFFSET_NM {
                return Err("opening exceeds native polygon stroke limits");
            }
        }
        PadShape::Circle | PadShape::Oval => {}
        PadShape::Compound { .. } | PadShape::ChamferedRectangle { .. } | PadShape::Trapezoid { .. } => {
            return Err("opening requires an analytic land offset");
        }
    }
    Ok(Some(geometry))
}

/// A sharp pad uses its local X offset for rounding. Uniform offsets grow or shrink an
/// existing corner directly, while asymmetric offsets retain its ratio to the smaller side.
fn corner_radius(radius: i64, [dx, dy]: [i64; 2], old_min: i64, new_min: i64) -> i64 {
    let adjusted = if radius == 0 || dx == dy { radius + dx } else { (radius as f64 * new_min as f64 / old_min as f64).round() as i64 };
    adjusted.clamp(0, new_min / 2)
}

/// Return one edge's signed delta in nanometres before expanding the full dimension.
pub(crate) fn edge_delta(dimension: i64, margin: i64, ratio: f64) -> Result<i64, &'static str> {
    let delta = (dimension as f64 * ratio + margin as f64).round();
    if delta.abs() > pcbcraft_units::MAX_LENGTH_NM as f64 || !delta.is_finite() {
        return Err("clearance exceeds supported geometry limits");
    }
    Ok(delta as i64)
}
