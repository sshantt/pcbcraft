//! Discovery only. A kind identifies one authoritative record family, not a second
//! storage location or an assertion that a particular design meets a target.
use super::{CREATE, Property, RULE_KINDS, TiePolicy};
use crate::{board::matching_groups, nets::intent};
use serde::Serialize;
use serde_json::{Value, json};

/// Reserved set-valued rule kinds that combine by intersection under
/// [`TiePolicy::IntersectAllowedSet`] once authored. Their `authoring_command` in `rules.kinds`
/// remains `null` until set-valued rule storage and validation land.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowedSetKind {
    AllowedLayers,
    AllowedVias,
}

impl AllowedSetKind {
    /// Stable vocabulary order matching `rules.kinds`.
    pub const ALL: [Self; 2] = [Self::AllowedLayers, Self::AllowedVias];

    /// Exact kind name in `rules.kinds`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllowedLayers => "allowed_layers",
            Self::AllowedVias => "allowed_vias",
        }
    }

    /// Equal-level combination policy for set-valued rule kinds.
    pub fn tie_policy(self) -> TiePolicy {
        match self {
            Self::AllowedLayers | Self::AllowedVias => TiePolicy::IntersectAllowedSet,
        }
    }
}

/// Stable vocabulary in property order followed by specialist and reserved kinds.
/// A null authoring command means there is no writer for that kind in this build.
/// Only [`RULE_KINDS`] are design-rule dimensions: plated drill and slot limits are board rules
/// and net-class overrides that `rules.create` refuses, so they are not listed as rule kinds.
pub fn catalogue() -> Value {
    let mut kinds: Vec<_> = RULE_KINDS.into_iter().map(dimension).collect();
    for (kind, unit) in [("working_voltage", "V"), ("maximum_continuous_current", "A"), ("allowed_temperature_rise", "K")] {
        kinds.push(json!({
            "kind":kind, "owner":"electrical_intent", "targets":["net","net_class"],
            "unit":unit, "authoring_command":intent::SET
        }));
    }
    for (kind, maximum) in [("tolerance", matching_groups::MAX_TOLERANCE_NM), ("max_pair_skew_nm", matching_groups::MAX_PAIR_SKEW_NM)] {
        kinds.push(json!({
            "kind":kind, "owner":"matching_group", "targets":["board_matching_group"],
            "unit":"nm", "minimum":1, "maximum":maximum, "authoring_command":matching_groups::CREATE
        }));
    }
    for kind in AllowedSetKind::ALL {
        kinds.push(json!({"kind":kind.as_str(), "owner":"routing_policy", "targets":["net"], "unit":null, "authoring_command":null}));
    }
    for (kind, owner, target, unit) in [
        ("reference_net", "routing_policy", "net", None),
        ("impedance_target", "electrical_intent", "net", Some("ohm")),
        ("impedance_tolerance", "electrical_intent", "net", Some("ohm")),
        ("max_length_nm", "electrical_intent", "net", Some("nm")),
        ("max_delay_ps", "electrical_intent", "net", Some("ps")),
        ("pair_gap_nm", "pair_class", "differential_pair", Some("nm")),
        ("pair_width_nm", "pair_class", "differential_pair", Some("nm")),
        ("max_uncoupled_length_nm", "pair_class", "differential_pair", Some("nm")),
        ("max_skew_nm", "pair_class", "differential_pair", Some("nm")),
    ] {
        kinds.push(json!({"kind":kind, "owner":owner, "targets":[target], "unit":unit, "authoring_command":null}));
    }
    json!({"format":"pcbcraft-rule-kinds/1", "evaluation":"not_evaluated", "kinds":kinds})
}

/// Describe one kind that scoped rules can author. The role is `preference`, `maximum` or
/// `minimum`, in that order of precedence, and only clearance can also target a class pair.
fn dimension(property: Property) -> Value {
    let (minimum, maximum) = property.range();
    let role = match property.tie_policy() {
        TiePolicy::StricterMinimum => "minimum",
        TiePolicy::StricterMaximum => "maximum",
        TiePolicy::IntersectAllowedSet => "allowed_set",
        TiePolicy::MustAgree => "preference",
    };
    let targets: &[&str] = if property == Property::ClearanceNm {
        &["project", "board", "net_class", "part_group", "net", "layer", "layer_group", "object_kind", "region", "class_pair"]
    } else {
        &["project", "board", "net_class", "part_group", "net", "layer", "layer_group", "object_kind", "region"]
    };
    json!({
        "kind":property, "owner":"design_rule", "targets":targets,
        "unit":"nm", "minimum":minimum, "maximum":maximum, "role":role, "authoring_command":CREATE
    })
}
