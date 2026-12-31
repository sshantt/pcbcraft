//! Discovery only. A kind identifies one authoritative record family, not a second
//! storage location or an assertion that a particular design meets a target.
use super::{CREATE, Property, RULE_KINDS};
use crate::{board::matching_groups, directives, nets::intent};
use serde_json::{Value, json};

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
    // Schematic directives are the one authored home of these three targets. Update PCB copies
    // accepted ones into the board's `electrical_targets` as UNRESOLVED, not a second authority.
    let directive = Some(directives::SET);
    for (kind, owner, target, unit, command) in [
        ("allowed_layers", "routing_policy", "net", None, None),
        ("allowed_vias", "routing_policy", "net", None, None),
        ("reference_net", "schematic_directive", "net", None, directive),
        ("impedance_target", "schematic_directive", "net", Some("milliohm"), directive),
        ("impedance_tolerance", "electrical_intent", "net", Some("ohm"), None),
        ("max_length_nm", "electrical_intent", "net", Some("nm"), None),
        ("max_delay_ps", "electrical_intent", "net", Some("ps"), None),
        ("pair_gap_nm", "schematic_directive", "differential_pair", Some("nm"), directive),
        ("pair_width_nm", "pair_class", "differential_pair", Some("nm"), None),
        ("max_uncoupled_length_nm", "pair_class", "differential_pair", Some("nm"), None),
        ("max_skew_nm", "pair_class", "differential_pair", Some("nm"), None),
    ] {
        kinds.push(json!({"kind":kind, "owner":owner, "targets":[target], "unit":unit, "authoring_command":command}));
    }
    json!({"format":"pcbcraft-rule-kinds/1", "evaluation":"not_evaluated", "kinds":kinds})
}

fn dimension(property: Property) -> Value {
    let (minimum, maximum) = property.range();
    let role = if property.is_preference() {
        "preference"
    } else if property.is_maximum() {
        "maximum"
    } else {
        "minimum"
    };
    json!({
        "kind":property, "owner":"design_rule", "targets":["project","board","net_class","net"],
        "unit":"nm", "minimum":minimum, "maximum":maximum, "role":role, "authoring_command":CREATE
    })
}
