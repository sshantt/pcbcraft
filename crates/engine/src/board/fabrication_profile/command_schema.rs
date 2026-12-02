//! Structural command contract for fabrication constraints. The portable codec also checks
//! relationships between dimensions, spans and policies that JSON Schema cannot compare.

use super::{MAX_COPPER_LAYERS, MAX_DIMENSION_NM, MAX_MICROVIA_STACK_LEVELS, MAX_SILKSCREEN_NM, MAX_VIA_SPANS};
use serde_json::{Value, json};

fn object(properties: Value) -> Value {
    json!({"type":"object", "additionalProperties":false, "properties":properties})
}

fn integer(min: i64, max: i64) -> Value {
    json!({"type":"integer", "minimum":min, "maximum":max})
}

pub(super) fn constraints() -> Value {
    let positive = integer(1, MAX_DIMENSION_NM);
    let clearance = integer(0, MAX_DIMENSION_NM);
    let copper = object(json!({"min_trace_width_nm":positive, "min_copper_spacing_nm":positive, "copper_to_edge_clearance_nm":clearance}));
    let holes = object(json!({"min_finished_plated_hole_nm":positive, "min_tool_drill_plated_nm":positive,
        "min_finished_unplated_hole_nm":positive, "min_tool_drill_unplated_nm":positive,
        "min_via_land_diameter_nm":positive, "min_annular_ring_nm":clearance, "min_hole_to_hole_clearance_nm":positive}));
    let silk = object(json!({"min_text_height_nm":integer(1, MAX_SILKSCREEN_NM), "min_stroke_width_nm":integer(1, MAX_SILKSCREEN_NM),
        "min_pad_or_mask_clearance_nm":integer(0, MAX_SILKSCREEN_NM)}));
    let copper_index = integer(1, i64::from(MAX_COPPER_LAYERS));
    let spans = json!({"type":"array", "maxItems":MAX_VIA_SPANS, "uniqueItems":true, "items":{
        "type":"object", "additionalProperties":false, "required":["start_copper_index", "end_copper_index"],
        "properties":{"start_copper_index":copper_index, "end_copper_index":copper_index}}});
    let aspect = json!({"type":"string", "pattern":r"^(100|[1-9][0-9]?|([1-9][0-9]?|0)\.[0-9]*[1-9])$"});
    let policy = json!({"enum":["allowed", "restricted", "prohibited"]});
    let build = |properties: Value| {
        let mut result = object(properties);
        result["required"] = json!(["supported"]);
        result
    };
    let mut through = json!({"supported":{"type":"boolean"}, "min_drill_nm":positive, "min_finished_hole_nm":positive,
        "min_land_diameter_nm":positive, "min_annular_ring_nm":clearance, "max_aspect_ratio":aspect});
    let through_schema = build(through.clone());
    through["permitted_spans"] = spans.clone();
    through["stacked"] = policy.clone();
    through["staggered"] = policy.clone();
    let mut micro = build(json!({"supported":{"type":"boolean"}, "min_diameter_nm":positive, "max_diameter_nm":positive,
        "min_land_diameter_nm":positive, "min_annular_ring_nm":clearance, "max_aspect_ratio":aspect,
        "permitted_spans":spans, "stacked":policy, "staggered":policy, "max_stacked_levels":integer(1, i64::from(MAX_MICROVIA_STACK_LEVELS))}));
    micro["if"] = json!({"properties":{"supported":{"const":true}}});
    micro["then"] = json!({"required":["min_diameter_nm", "min_land_diameter_nm", "max_aspect_ratio", "permitted_spans"],
        "properties":{"permitted_spans":{"minItems":1}}});
    micro["else"] = json!({"propertyNames":{"enum":["supported", "permitted_spans"]}, "properties":{"permitted_spans":{"maxItems":0}}});
    object(json!({"copper":copper, "holes":holes, "silkscreen":silk,
        "via_capabilities":object(json!({"through":through_schema, "blind_buried":build(through), "microvia":micro}))}))
}
