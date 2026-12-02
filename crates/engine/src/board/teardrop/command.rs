//! One revision-checked transaction for via, T-junction and width-change teardrops.
use super::{
    Record, WidthChangeShape,
    edit::{self, Addition, Rule, RuleBlock},
};
use crate::{
    CommandError, Session,
    board::{
        assembly_profile::normalize_number,
        class_rules::Applied,
        drc::Outline,
        geometry::Contour,
        view::{BoardTarget, BoardView},
    },
    nets::{ClassTarget, class_target_schema},
    schematic::MAX_CENTER_NM,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Add and remove checked via, T-junction and width-change teardrop intents.
pub const EDIT_TEARDROPS: &str = "pcb.edit_teardrops";

const EDITS_ERROR: &str = "`edits` must contain bounded add and remove lists with valid teardrop dimensions";

pub(crate) struct Batch;

/// Describe a proposed width-change joint; its geometry and default length come from the board.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WidthAdd {
    pub(super) id: Uuid,
    pub(super) track: Uuid,
    pub(super) other_track: Uuid,
    #[serde(default)]
    pub(super) length_nm: Option<i64>,
    #[serde(default)]
    pub(super) shape: WidthChangeShape,
}

/// Discover end-to-end transitions on the whole board or selected intended nets.
#[derive(Clone, Debug)]
pub(super) enum WidthScope {
    Board { shape: WidthChangeShape },
    Nets { nets: Vec<ClassTarget>, shape: WidthChangeShape },
}

/// Derive stable board-local identity from both track IDs, in canonical order.
pub(super) fn discovered_taper_id(board: Uuid, first: Uuid, second: Uuid) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(b"pcbcraft:width-change-taper:1\0");
    digest.update(board.as_bytes());
    digest.update(first.min(second).as_bytes());
    digest.update(first.max(second).as_bytes());
    let hash = digest.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Normalize integer-valued JSON numbers in command teardrop parameters (e.g. `100.0` -> `100`)
/// without altering fractional numbers, so runtime validation matches the JSON Schema `integer`
/// type while native document persistence keeps strict integer syntax.
fn normalize_record_numbers(value: &mut Value) {
    let Some(parameters) = value.as_object_mut().and_then(|record| record.get_mut("parameters")).and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["width_pct", "max_length_nm", "max_width_nm"] {
        if let Some(field) = parameters.get_mut(key) {
            normalize_number(field);
        }
    }
    if let Some(length) = parameters.get_mut("length").and_then(Value::as_object_mut) {
        for key in ["percent", "nanometres"] {
            if let Some(field) = length.get_mut(key) {
                normalize_number(field);
            }
        }
    }
}

/// Validate `width_change_scope` container structure and array length bounds in O(1) time.
fn validate_width_scope_header(value: &Value) -> Result<(), CommandError> {
    let Some(object) = value.as_object() else {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    };
    if let Some(shape) = object.get("shape")
        && !matches!(shape.as_str(), Some("straight" | "curved"))
    {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    }
    match object.get("kind").and_then(Value::as_str) {
        Some("board") => {
            if object.keys().any(|key| !matches!(key.as_str(), "kind" | "shape")) {
                return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
            }
        }
        Some("nets") => {
            if object.keys().any(|key| !matches!(key.as_str(), "kind" | "nets" | "shape")) {
                return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
            }
            let Some(nets) = object.get("nets").and_then(Value::as_array) else {
                return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
            };
            if nets.is_empty() || nets.len() > edit::MAX_INTENTS {
                return Err(CommandError::InvalidParams("select a bounded, nonempty set of nets".into()));
            }
        }
        _ => return Err(CommandError::InvalidParams(EDITS_ERROR.into())),
    }
    Ok(())
}

/// Validate `edits` container structure and array length bounds in O(1) time without walking records.
pub(crate) fn validate_edits_header(value: &Value) -> Result<(), CommandError> {
    let Some(object) = value.as_object() else {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    };
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "add" | "add_junctions" | "add_width_changes" | "width_change_scope" | "remove" | "remove_width_changes" | "width_change_auto_regen"
        )
    }) {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    }
    let (Some(add), Some(remove)) = (object.get("add").and_then(Value::as_array), object.get("remove").and_then(Value::as_array)) else {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    };
    let junctions = match object.get("add_junctions") {
        Some(value) => value.as_array().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?.len(),
        None => 0,
    };
    let width_adds = match object.get("add_width_changes") {
        Some(value) => value.as_array().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?.len(),
        None => 0,
    };
    let width_removes = match object.get("remove_width_changes") {
        Some(value) => value.as_array().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?.len(),
        None => 0,
    };
    if let Some(flag) = object.get("width_change_auto_regen")
        && !flag.is_boolean()
    {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    }
    if let Some(scope) = object.get("width_change_scope") {
        validate_width_scope_header(scope)?;
    }
    if add.len().saturating_add(junctions).saturating_add(width_adds) > edit::MAX_INTENTS
        || remove.len().saturating_add(width_removes) > edit::MAX_INTENTS
        || junctions > edit::MAX_JUNCTIONS
    {
        return Err(CommandError::InvalidParams(EDITS_ERROR.into()));
    }
    Ok(())
}

/// Parse and validate one via or T-junction addition record with JSON Schema integer normalization.
pub(super) fn parse_record(value: &Value, is_junction: bool) -> Result<Record, CommandError> {
    let mut normalized = value.clone();
    normalize_record_numbers(&mut normalized);
    let record: Record = serde_json::from_value(normalized).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
    let attachment_ok = if is_junction {
        record.host_track.is_some() && record.via.is_none() && record.width_change.is_none()
    } else {
        record.via.is_some() && record.host_track.is_none() && record.width_change.is_none()
    };
    if !attachment_ok {
        return Err(CommandError::InvalidParams("use via in add, or host_track in add_junctions".into()));
    }
    record.parameters.validate().map_err(|_| CommandError::InvalidParams("invalid teardrop dimensions".into()))?;
    Ok(record)
}

/// Parse and validate one width-change addition request with JSON Schema integer normalization.
pub(super) fn parse_width_add(value: &Value) -> Result<WidthAdd, CommandError> {
    let mut normalized = value.clone();
    if let Some(length) = normalized.as_object_mut().and_then(|object| object.get_mut("length_nm")) {
        normalize_number(length);
    }
    let request: WidthAdd = serde_json::from_value(normalized).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
    if request.length_nm.is_some_and(|length| !(1..=MAX_CENTER_NM).contains(&length)) {
        return Err(CommandError::InvalidParams("invalid width-change taper length".into()));
    }
    Ok(request)
}

/// Parse and validate a board or net-scoped width-change discovery request.
pub(super) fn parse_width_scope(value: &Value) -> Result<WidthScope, CommandError> {
    validate_width_scope_header(value)?;
    let object = value.as_object().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
    let shape = match object.get("shape").and_then(Value::as_str) {
        None | Some("straight") => WidthChangeShape::Straight,
        Some("curved") => WidthChangeShape::Curved,
        _ => return Err(CommandError::InvalidParams(EDITS_ERROR.into())),
    };
    match object.get("kind").and_then(Value::as_str) {
        Some("board") => Ok(WidthScope::Board { shape }),
        Some("nets") => {
            let values = object.get("nets").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
            let mut nets = Vec::with_capacity(values.len());
            for item in values {
                nets.push(ClassTarget::parse(item)?);
            }
            Ok(WidthScope::Nets { nets, shape })
        }
        _ => Err(CommandError::InvalidParams(EDITS_ERROR.into())),
    }
}

impl Batch {
    /// Bound all edit lists and refuse parameters outside the stored dimension vocabulary.
    pub(crate) fn parse(value: &Value) -> Result<Self, CommandError> {
        validate_edits_header(value)?;
        let object = value.as_object().ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
        let add_values = object.get("add").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
        let junction_values = object.get("add_junctions").and_then(Value::as_array);
        let width_add_values = object.get("add_width_changes").and_then(Value::as_array);
        let remove_values = object.get("remove").and_then(Value::as_array).ok_or_else(|| CommandError::InvalidParams(EDITS_ERROR.into()))?;
        let width_remove_values = object.get("remove_width_changes").and_then(Value::as_array);
        for value in add_values {
            parse_record(value, false)?;
        }
        if let Some(junctions) = junction_values {
            for value in junctions {
                parse_record(value, true)?;
            }
        }
        if let Some(width_adds) = width_add_values {
            for value in width_adds {
                parse_width_add(value)?;
            }
        }
        if let Some(scope) = object.get("width_change_scope") {
            parse_width_scope(scope)?;
        }
        for value in remove_values {
            let _: Uuid = serde_json::from_value(value.clone()).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
        }
        if let Some(width_removes) = width_remove_values {
            for value in width_removes {
                let _: Uuid = serde_json::from_value(value.clone()).map_err(|_| CommandError::InvalidParams(EDITS_ERROR.into()))?;
            }
        }
        Ok(Self)
    }
}

/// Publish the bounded board-local record vocabulary in the shared catalog.
pub(crate) fn schema() -> Value {
    let uuid = json!({"type":"string","format":"uuid"});
    let dimension = json!({"type":"integer","minimum":1,"maximum":MAX_CENTER_NM});
    let percent = json!({"type":"integer","minimum":1,"maximum":u16::MAX});
    let cap = json!({"anyOf":[dimension,{"type":"null"}]});
    let shape = json!({"type":"string","enum":["straight","curved"]});
    let class_target = class_target_schema();
    let additions = |attachment: &str, limit: usize| {
        json!({"type":"array","maxItems":limit,"items":{
        "type":"object","additionalProperties":false,"required":["id",attachment,"track","parameters"],"properties":{
            "id":uuid,(attachment):uuid,"track":uuid,"parameters":{"type":"object","additionalProperties":false,
                "required":["length","width_pct"],"properties":{"width_pct":percent,"max_length_nm":cap,"max_width_nm":cap,
                "length":{"oneOf":[
                    {"type":"object","additionalProperties":false,"required":["percent"],"properties":{"percent":percent}},
                    {"type":"object","additionalProperties":false,"required":["nanometres"],"properties":{"nanometres":dimension}}
                ]}}}
        }}})
    };
    let combined_limit: Vec<Value> = (1..=edit::MAX_JUNCTIONS)
        .map(|junctions| {
            json!({
                "if": {"properties": {"add_junctions": {"minItems": junctions}}},
                "then": {"properties": {"add": {"maxItems": edit::MAX_INTENTS - junctions}}}
            })
        })
        .collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["add", "remove"],
        "properties": {
            "add": additions("via", edit::MAX_INTENTS),
            "add_junctions": additions("host_track", edit::MAX_JUNCTIONS),
            "add_width_changes": {
                "type": "array",
                "maxItems": edit::MAX_INTENTS,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "track", "other_track"],
                    "properties": {
                        "id": uuid,
                        "track": uuid,
                        "other_track": uuid,
                        "length_nm": cap,
                        "shape": shape
                    }
                }
            },
            "width_change_scope": {
                "oneOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind"],
                        "properties": {"kind": {"const": "board"}, "shape": shape}
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "nets"],
                        "properties": {
                            "kind": {"const": "nets"},
                            "shape": shape,
                            "nets": {"type": "array", "minItems": 1, "maxItems": edit::MAX_INTENTS, "items": class_target}
                        }
                    }
                ]
            },
            "width_change_auto_regen": {"type": "boolean"},
            "remove_width_changes": {"type": "array", "maxItems": edit::MAX_INTENTS, "items": uuid},
            "remove": {"type": "array", "maxItems": edit::MAX_INTENTS, "items": uuid}
        },
        "if": {"required": ["add_junctions"]},
        "then": {"allOf": combined_limit}
    })
}

/// Use the same edge decision for both initial intent authoring and prepared moves.
pub(super) fn check_edge(
    board: BoardView<'_>,
    outline: &Outline,
    shape: &Contour,
    policy: Option<&Applied>,
) -> Result<Option<RuleBlock>, CommandError> {
    let outside = !outline.contains(shape);
    let edge = outline.blocking_edge(shape, outside).ok_or_else(|| CommandError::Unavailable("teardrop outline has no addressable edges".into()))?;
    Ok(edge_block(board, policy, outside, edge))
}

/// Classify the selected edge identically for authored and regenerated tapers.
pub(super) fn edge_block(
    board: BoardView<'_>,
    policy: Option<&Applied>,
    outside: bool,
    (drawing, actual_nm, crosses): (Uuid, f64, bool),
) -> Option<RuleBlock> {
    let values = board.effective_rules().values;
    let required_nm = policy.map_or(values, |rules| rules.hard_values(values)).edge_clearance_nm;
    let rule = if outside {
        Some(Rule::OutsideBoardOutline)
    } else if crosses {
        Some(Rule::BoardEdgeCrossing)
    } else if actual_nm < required_nm as f64 {
        Some(Rule::BoardEdgeClearance)
    } else {
        None
    };
    rule.map(|rule| RuleBlock { rule, other_object: drawing.to_string(), required_nm, actual_nm })
}

/// A zero-radius convex core is the exact derived teardrop polygon.
pub(super) fn contour(addition: &Addition) -> Contour {
    addition.copper.contour.clone()
}

impl Session {
    /// Preview or publish the entire checked batch through the same resumable planner used by
    /// interactive and live-control hosts; a stale revision or evaluation error edits nothing.
    pub(crate) fn edit_teardrops(&mut self, params: &Value) -> Result<Value, CommandError> {
        let mut job = self.prepare_copper_edit(EDIT_TEARDROPS, params)?;
        while !job.step(128) {}
        let prepared = job.take_result()?.ok_or_else(|| CommandError::Unavailable("teardrop edit preparation produced no result".into()))?;
        let (_, report) = self.commit_copper_edit_with_report(prepared)?;
        report.ok_or_else(|| CommandError::Unavailable("teardrop edit produced no report".into()))
    }
}

/// Report authored edits and disposable copper separately; neither preview nor saving stores vertices.
pub(super) fn report(target: BoardTarget, diff: &edit::Plan, added: &[Record], removed: &[Record], dry_run: bool) -> Value {
    let rejected: Vec<_> = diff.rejected.iter().map(|rejected| json!({"intent":rejected.intent.record,"reason":rejected.reason})).collect();
    let copper: Vec<_> = diff
        .added
        .iter()
        .map(|addition| json!({"id":addition.intent.record.id,"layer":addition.copper.layer,"vertices":addition.copper.contour.vertices()}))
        .collect();
    json!({"board":target.board,"dry_run":dry_run,"added":added,"removed":removed,"rejected":rejected,"copper":copper})
}
