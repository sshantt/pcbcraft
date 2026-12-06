//! Classes refer to differential pair records; membership never changes a pair's identity or nets.

mod adoption;

use super::{Catalog, MAX_CLASSES, validate_name};
use crate::board::assembly_profile::integer;
use crate::{
    CommandError, Project, Session,
    nets::{MAX_PAIRS, PairEditSource},
    persistence::{Documents, DocumentsEncoder, present},
};
use adoption::OccurrencePreparation;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

pub(crate) const FORMAT: &str = "pcbcraft-net-classes/5";
const MAX_MEMBERSHIPS: usize = 8192;
/// Create or replace a pair class by UUID, including its complete membership.
pub const SET_PAIR_CLASS: &str = "pair_classes.set";
/// Remove one class without removing any differential pair.
pub const REMOVE_PAIR_CLASS: &str = "pair_classes.remove";
/// Resolve the sparse dimensions and their provenance without applying them.
pub const RESOLVE_PAIR_CLASS: &str = "pair_classes.resolve";

/// Sparse dimensions for one copper layer or a higher-precedence rule at the query location.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairDimensions {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub gap_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub width_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_gap_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_width_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_max_length_nm: Option<i64>,
}

const MAX_LAYER_ROWS: usize = 64;

impl PairDimensions {
    /// Resolve each omitted dimension against the supplied lower-precedence row.
    fn over(self, base: Self) -> Self {
        Self {
            gap_nm: self.gap_nm.or(base.gap_nm),
            width_nm: self.width_nm.or(base.width_nm),
            neck_gap_nm: self.neck_gap_nm.or(base.neck_gap_nm),
            neck_width_nm: self.neck_width_nm.or(base.neck_width_nm),
            neck_max_length_nm: self.neck_max_length_nm.or(base.neck_max_length_nm),
        }
    }

    /// Reject out-of-range lengths and neck dimensions larger than their ordinary dimensions.
    fn validate(self) -> Result<(), String> {
        if [self.gap_nm, self.width_nm, self.neck_gap_nm, self.neck_width_nm, self.neck_max_length_nm]
            .into_iter()
            .flatten()
            .any(|v| !(0..=crate::schematic::MAX_CENTER_NM).contains(&v))
        {
            return Err("Pair class dimensions must be integer nanometres within the board coordinate range.".into());
        }
        if self.neck_gap_nm.zip(self.gap_nm).is_some_and(|(neck, normal)| neck > normal)
            || self.neck_width_nm.zip(self.width_nm).is_some_and(|(neck, normal)| neck > normal)
        {
            return Err("Pair neck gap and width cannot exceed the ordinary gap and width.".into());
        }
        Ok(())
    }
}

/// Pair classes have their own identity and optional reference to ordinary net rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairClass {
    pub id: Uuid,
    pub name: String,
    pub priority: u32,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub net_class: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub gap_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub width_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_gap_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_width_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub neck_max_length_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "stored_layers")]
    pub layers: BTreeMap<Uuid, PairDimensions>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub max_uncoupled_nm: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub max_skew_nm: Option<i64>,
    pub pairs: Vec<Uuid>,
}

/// Read native rows before a map decoder can coalesce repeated authored keys.
fn stored_layers<'de, D: serde::Deserializer<'de>>(de: D) -> Result<BTreeMap<Uuid, PairDimensions>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = BTreeMap<Uuid, PairDimensions>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a nonempty map of distinct canonical copper layer IDs")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut rows = BTreeMap::new();
            while let Some(key) = map.next_key::<String>()? {
                let Some(id) = parse_canonical_non_nil_uuid(&key) else {
                    return Err(serde::de::Error::custom("Invalid copper layer ID."));
                };
                if rows.len() == MAX_LAYER_ROWS || rows.contains_key(&id) {
                    return Err(serde::de::Error::custom("Use at most 64 distinct copper layer IDs."));
                }
                rows.insert(id, map.next_value()?);
            }
            if rows.is_empty() {
                return Err(serde::de::Error::custom("Omit empty layer overrides."));
            }
            Ok(rows)
        }
    }
    de.deserialize_map(Visitor)
}

/// An explicitly present pair-class array is nonempty; net-only catalogs omit it.
pub(super) fn nonempty_definitions<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<PairClass>, D::Error> {
    let classes = Vec::<PairClass>::deserialize(de)?;
    if classes.is_empty() || classes.len() > MAX_CLASSES {
        return Err(serde::de::Error::custom("Omit the pair-class list or provide 1–256 definitions."));
    }
    Ok(classes)
}

/// Identify commands that use the shared deferred pair-class preparation path.
pub fn is_pair_class_edit(command: &str) -> bool {
    matches!(command, SET_PAIR_CLASS | REMOVE_PAIR_CLASS)
}

/// Canonical lowercase hyphenated non-nil UUID schema so `uniqueItems` and `propertyNames`
/// reject differently-cased duplicate spellings identically to runtime validation.
fn canonical_non_nil_uuid_schema() -> Value {
    json!({
        "type": "string",
        "format": "uuid",
        "not": { "const": Uuid::nil() },
        "minLength": 36,
        "maxLength": 36,
        "pattern": "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
    })
}

/// Accept only the canonical lowercase 36-character hyphenated spelling of a non-nil UUID.
fn parse_canonical_non_nil_uuid(text: &str) -> Option<Uuid> {
    (text.len() == 36).then(|| Uuid::parse_str(text).ok()).flatten().filter(|id| !id.is_nil() && id.to_string() == text)
}

/// Independent bounded set of pair UUIDs; a class name never identifies a pair.
pub(crate) fn members_schema() -> Value {
    json!({"type":"array","items":canonical_non_nil_uuid_schema(),"maxItems":MAX_PAIRS,"uniqueItems":true})
}

impl PairClass {
    /// Read the default row independently of any layer overrides.
    fn defaults(&self) -> PairDimensions {
        PairDimensions {
            gap_nm: self.gap_nm,
            width_nm: self.width_nm,
            neck_gap_nm: self.neck_gap_nm,
            neck_width_nm: self.neck_width_nm,
            neck_max_length_nm: self.neck_max_length_nm,
        }
    }
}

/// Describe a sparse, bounded object containing only integer-nanometre dimensions.
pub(crate) fn dimensions_schema() -> Value {
    let length = json!({"type":"integer","minimum":0,"maximum":crate::schematic::MAX_CENTER_NM});
    json!({"type":"object","additionalProperties":false,"properties":{
        "gap_nm":length,"width_nm":length,"neck_gap_nm":length,"neck_width_nm":length,"neck_max_length_nm":length
    }})
}

/// Layer keys are stable copper-layer UUIDs, not display names or stack positions.
pub(crate) fn layers_schema() -> Value {
    json!({"type":"object","maxProperties":MAX_LAYER_ROWS,"propertyNames":canonical_non_nil_uuid_schema(),"additionalProperties":dimensions_schema()})
}

/// Parse a complete bounded map of layer overrides, rejecting duplicate, uppercase, nil and invalid rows.
pub(crate) fn parse_layers(value: &Value) -> Result<BTreeMap<Uuid, PairDimensions>, CommandError> {
    let Some(object) = value.as_object() else {
        return Err(CommandError::InvalidParams("Layer overrides must be a JSON object.".into()));
    };
    if object.len() > MAX_LAYER_ROWS {
        return Err(CommandError::InvalidParams("Use at most 64 distinct non-nil copper layer IDs.".into()));
    }
    let mut layers = BTreeMap::new();
    for (key, row_value) in object {
        let Some(id) = parse_canonical_non_nil_uuid(key) else {
            return Err(CommandError::InvalidParams("Use at most 64 distinct non-nil copper layer IDs.".into()));
        };
        let row = parse_dimensions(row_value)?;
        if layers.insert(id, row).is_some() {
            return Err(CommandError::InvalidParams("Use at most 64 distinct non-nil copper layer IDs.".into()));
        }
    }
    Ok(layers)
}

/// Read a sparse dimensions object and reject contradictory values before resolving it.
pub(crate) fn parse_dimensions(value: &Value) -> Result<PairDimensions, CommandError> {
    let object =
        value.as_object().filter(|row| row.len() <= 5).ok_or_else(|| CommandError::InvalidParams("Expected a sparse dimensions object.".into()))?;
    let mut dimensions = PairDimensions::default();
    for (key, value) in object {
        let field = match key.as_str() {
            "gap_nm" => &mut dimensions.gap_nm,
            "width_nm" => &mut dimensions.width_nm,
            "neck_gap_nm" => &mut dimensions.neck_gap_nm,
            "neck_width_nm" => &mut dimensions.neck_width_nm,
            "neck_max_length_nm" => &mut dimensions.neck_max_length_nm,
            _ => return Err(CommandError::InvalidParams("Unknown pair dimension.".into())),
        };
        *field = Some(integer(value).ok_or_else(|| CommandError::InvalidParams("Expected an integer dimension.".into()))?);
    }
    dimensions.validate().map_err(CommandError::InvalidParams)?;
    Ok(dimensions)
}

/// Reject oversize, repeated, non-canonical or nil members without sorting away duplicates.
pub(crate) fn parse_members(value: &Value) -> Result<Vec<Uuid>, CommandError> {
    let Some(items) = value.as_array() else {
        return Err(CommandError::InvalidParams("Pair membership must be a JSON array.".into()));
    };
    if items.len() > MAX_PAIRS {
        return Err(CommandError::CapExceeded("Too many pair members.".into()));
    }
    let mut seen = BTreeSet::new();
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_str().and_then(parse_canonical_non_nil_uuid) else {
            return Err(CommandError::InvalidParams("Pair membership requires distinct non-nil lowercase hyphenated UUIDs.".into()));
        };
        if !seen.insert(id) {
            return Err(CommandError::InvalidParams("Pair membership requires distinct non-nil lowercase hyphenated UUIDs.".into()));
        }
        ids.push(id);
    }
    Ok(ids)
}

impl Catalog {
    /// Reject incompatible references and noncanonical catalog fields on authoring and load.
    pub(crate) fn validate_pair_classes(&self) -> Result<(), String> {
        if self.pair_classes.len() > MAX_CLASSES || !self.pair_classes.is_sorted_by(|a, b| a.id < b.id) {
            return Err("Pair classes need bounded, unique IDs in canonical order.".into());
        }
        if self.pair_classes.iter().map(|class| class.pairs.len()).sum::<usize>() > MAX_MEMBERSHIPS {
            return Err("Pair-class membership total exceeds 8192 entries.".into());
        }
        let mut names = BTreeSet::new();
        for class in &self.pair_classes {
            validate_name(&class.name)?;
            if class.id.is_nil() || self.get(class.id).is_some() || !names.insert(class.name.to_lowercase()) {
                return Err("Pair classes need distinct names and IDs separate from net classes.".into());
            }
            if class.net_class.is_some_and(|id| self.get(id).is_none()) {
                return Err("Pair class refers to an unknown net class.".into());
            }
            if class.pairs.len() > MAX_PAIRS || class.pairs.iter().any(Uuid::is_nil) || !class.pairs.is_sorted_by(|a, b| a < b) {
                return Err("Pair class members must be unique non-nil UUIDs in canonical order.".into());
            }
            let default = class.defaults();
            default.validate()?;
            if class.layers.len() > MAX_LAYER_ROWS || class.layers.keys().any(Uuid::is_nil) {
                return Err("Use at most 64 non-nil copper layer IDs.".into());
            }
            for row in class.layers.values() {
                row.over(default).validate()?;
            }
            if [class.max_uncoupled_nm, class.max_skew_nm].into_iter().flatten().any(|value| !(0..=crate::schematic::MAX_CENTER_NM).contains(&value))
            {
                return Err("Pair class dimensions must be integer nanometres within the board coordinate range.".into());
            }
        }
        Ok(())
    }

    /// Change only the announced catalog header; do not upgrade a net-only catalog.
    pub(crate) fn select_pair_format(&mut self) {
        self.format = if self.pair_classes.is_empty() { super::FORMAT } else { FORMAT }.into();
    }
}

impl Project {
    /// Validate membership against saved relationship UUIDs, including pairs needing review.
    pub(crate) fn validate_pair_memberships(&self) -> Result<(), String> {
        let pairs = self.differential_pairs();
        if self.net_classes.pair_classes.iter().flat_map(|class| &class.pairs).any(|id| pairs.binary_search_by_key(id, |pair| pair.id).is_err()) {
            return Err("Pair class refers to an unknown differential pair.".into());
        }
        Ok(())
    }

    /// Apply the prepared, UUID-sorted removal list without changing any other class.
    pub(crate) fn forget_pair_class_membership(&mut self, pair_id: Uuid, affected_classes: &[Uuid]) {
        if affected_classes.is_empty() {
            return;
        }
        for class in &mut Arc::make_mut(&mut self.net_classes).pair_classes {
            if affected_classes.binary_search(&class.id).is_ok() {
                class.pairs.retain(|id| *id != pair_id);
            }
        }
    }
}

/// Optional UUID parameters carry a typed UUID when present; null is not a command value.
fn optional_id(params: &Value, key: &str) -> Result<Option<Uuid>, CommandError> {
    params.get(key).map(|value| serde_json::from_value(value.clone()).map_err(|error| CommandError::InvalidParams(error.to_string()))).transpose()
}

/// Resolve a class-level dimension by explicit priority, then stricter value (larger minimum or
/// smaller maximum), then stable UUID. Only equal-priority disagreement is a conflict.
fn dimension(classes: &[&PairClass], select: impl Fn(&PairClass) -> Option<i64>, minimum: bool) -> Value {
    let mut rows: Vec<_> = classes.iter().filter_map(|class| select(class).map(|value| (value, *class))).collect();
    rows.sort_by_key(|(value, class)| (Reverse(class.priority), if minimum { -*value } else { *value }, class.id));
    let Some((value, winner)) = rows.first().copied() else { return Value::Null };
    let conflict = rows.iter().skip(1).any(|(other, class)| class.priority == winner.priority && *other != value);
    json!({"value_nm":value,"winner":winner.id,"conflict":conflict,
        "opinions":rows.into_iter().map(|(value,class)| json!({"class":class.id,"value_nm":value})).collect::<Vec<_>>()})
}

/// Rank and provenance of a single possible value, independently of the dimension.
struct Contribution {
    value: i64,
    level: u8,
    priority: u32,
    class: Option<Uuid>,
    source: &'static str,
}

impl Contribution {
    /// Preserve the winning and losing source, including the class when one provided it.
    fn report(&self) -> Value {
        json!({"value_nm":self.value,"source":self.source,"class":self.class})
    }
}

/// Context supplied by the addressed copper rule consumer. A region is the rule already selected
/// for this location; the class catalog never tries to infer geographical scope.
#[derive(Default)]
pub(crate) struct PairResolutionContext {
    pub layer: Option<Uuid>,
    pub region: Option<PairDimensions>,
    pub pair_override: Option<PairDimensions>,
    pub board_defaults: PairDimensions,
    pub from_endpoint_nm: Option<i64>,
}

/// Resolve one field by source, explicit priority, stricter value and stable class identity.
/// Only disagreement at the winning source level and priority is a conflict.
fn resolve_dimension(
    classes: &[&PairClass],
    catalog: &Catalog,
    ctx: &PairResolutionContext,
    select: impl Fn(PairDimensions) -> Option<i64>,
    net_property: Option<crate::net_classes::Property>,
    minimum: bool,
) -> Value {
    let mut rows = Vec::new();
    let mut add = |value: Option<i64>, level, priority, class, source| {
        if let Some(value) = value {
            rows.push(Contribution { value, level, priority, class, source });
        }
    };
    add(ctx.region.and_then(&select), 0, 0, None, "region");
    add(ctx.pair_override.and_then(&select), 1, 0, None, "pair_override");
    for class in classes {
        let row = ctx.layer.and_then(|layer| class.layers.get(&layer).copied());
        add(row.and_then(&select), 2, class.priority, Some(class.id), "class/layer");
        add(select(class.defaults()), 3, class.priority, Some(class.id), "class/default");
        if let Some((reference, property)) = class.net_class.zip(net_property)
            && let Some(net_class) = catalog.get(reference)
        {
            add(net_class.rules.get(&property).copied(), 4, class.priority, Some(reference), "net_class");
        }
    }
    add(select(ctx.board_defaults), 5, 0, None, "board_default");
    rows.sort_by_key(|row| (row.level, Reverse(row.priority), if minimum { -row.value } else { row.value }, row.class));
    let Some(winner) = rows.first() else { return Value::Null };
    let conflict = rows.iter().skip(1).any(|row| row.level == winner.level && row.priority == winner.priority && row.value != winner.value);
    json!({"value_nm":winner.value,"source":winner.source,"winner":winner.class,"conflict":conflict,
        "opinions":rows.iter().map(Contribution::report).collect::<Vec<_>>()})
}

/// Combine the class catalog with the supplied rule context; a neck value applies only within
/// the inclusive neck length. The query reports effective and ordinary values separately.
pub(crate) fn resolve_dimensions(classes: &[&PairClass], catalog: &Catalog, ctx: &PairResolutionContext) -> Value {
    let gap = resolve_dimension(classes, catalog, ctx, |row| row.gap_nm, None, true);
    let width = resolve_dimension(classes, catalog, ctx, |row| row.width_nm, Some(super::Property::PreferredTrackWidthNm), true);
    let neck_gap = resolve_dimension(classes, catalog, ctx, |row| row.neck_gap_nm, None, true);
    let neck_width = resolve_dimension(classes, catalog, ctx, |row| row.neck_width_nm, None, true);
    let neck_length = resolve_dimension(classes, catalog, ctx, |row| row.neck_max_length_nm, None, false);
    let in_neck = ctx.from_endpoint_nm.zip(neck_length["value_nm"].as_i64()).is_some_and(|(distance, limit)| distance <= limit);
    let neck_applies = |neck: &Value, ordinary: &Value| {
        in_neck && neck["value_nm"].as_i64().is_some_and(|neck| ordinary["value_nm"].as_i64().is_none_or(|ordinary| neck <= ordinary))
    };
    json!({"gap_nm":gap,"width_nm":width,"neck_gap_nm":neck_gap,"neck_width_nm":neck_width,"neck_max_length_nm":neck_length,
        "effective_gap_nm":if neck_applies(&neck_gap, &gap) { &neck_gap } else { &gap },
        "effective_width_nm":if neck_applies(&neck_width, &width) { &neck_width } else { &width }})
}

/// Owns a validated, size-checked pair-class candidate. Only the session can adopt it,
/// after rechecking its captured snapshot authority.
pub struct PreparedPairClassEdit {
    source: PairEditSource,
    command: &'static str,
    params: Value,
    replacement: Option<(Arc<Project>, u64)>,
    preview: Value,
}

impl PreparedPairClassEdit {
    /// Only an actual publication needs a live request commit grant; previews and no-ops do not.
    pub fn is_effectful(&self) -> bool {
        self.params["dry_run"].as_bool() != Some(true) && self.replacement.is_some()
    }
}

/// Incremental native document sizing for one prepared pair-class candidate, matching `encode_documents`.
struct PairClassDocumentProbe {
    candidate: Arc<Project>,
    highest: u64,
    preview: Value,
    encoder: Box<DocumentsEncoder>,
    releasing: Option<Documents>,
}

/// Prepare a catalog on its captured snapshot. Occurrence validation (and first-use legacy
/// adoption) yields between records; exact document sizing uses the native Save encoder.
/// Dropping the job publishes nothing.
pub struct PairClassEditJob {
    source: PairEditSource,
    occurrences: Option<Box<OccurrencePreparation>>,
    occurrence_work: usize,
    revision: u64,
    command: &'static str,
    params: Value,
    probe: Option<PairClassDocumentProbe>,
    result: Option<Result<PreparedPairClassEdit, CommandError>>,
    done: bool,
}

impl PairClassEditJob {
    /// Snapshot authority to check while the job is pending, before dropping obsolete work.
    pub fn source(&self) -> &PairEditSource {
        &self.source
    }

    /// Completed metered occurrence-preparation units before entering native document sizing.
    pub fn occurrence_work_done(&self) -> usize {
        self.occurrence_work
    }

    /// Completed native writer units after the candidate enters document sizing.
    pub fn document_work_done(&self) -> Option<usize> {
        self.probe.as_ref().map(|probe| probe.encoder.work_done())
    }

    /// Advance candidate preparation or one bounded batch of the native Save writer.
    /// A zero budget performs no work. No session, history or editor state is accessed.
    pub fn step(&mut self, records: usize) -> bool {
        if self.done || records == 0 {
            return self.done;
        }
        if let Some(result) = self.advance(records).transpose() {
            self.done = true;
            self.result = Some(result);
        }
        self.done
    }

    /// Take the terminal candidate or typed refusal once; a pending job produces no output.
    ///
    /// # Errors
    /// Invalid pair-class data or native document capacity can reject the candidate.
    pub fn take_result(&mut self) -> Result<Option<PreparedPairClassEdit>, CommandError> {
        self.result.take().transpose()
    }

    /// Change only the catalog and (on first use) storage metadata, never electrical topology.
    fn advance(&mut self, records: usize) -> Result<Option<PreparedPairClassEdit>, CommandError> {
        if let Some(occurrences) = &mut self.occurrences {
            let done = occurrences.step(records).map_err(CommandError::InvalidParams)?;
            self.occurrence_work = occurrences.work_done();
            if !done {
                return Ok(None);
            }
            let occurrences = self.occurrences.take().ok_or_else(|| CommandError::Unavailable("Missing occurrence preparation.".into()))?;
            let (candidate, preview, instances) = occurrences.finish();
            let encoder = Box::new(DocumentsEncoder::with_adopted_instances(candidate.clone(), instances));
            self.probe = Some(PairClassDocumentProbe { candidate, highest: self.revision, preview, encoder, releasing: None });
            return Ok(None);
        }
        if let Some(probe) = &mut self.probe {
            if let Some(documents) = &mut probe.releasing {
                for _ in 0..records {
                    if documents.pop_first().is_none() {
                        let probe = self.probe.take().ok_or_else(|| CommandError::Unavailable("Pair-class probe lost its candidate.".into()))?;
                        return Ok(Some(PreparedPairClassEdit {
                            source: self.source.clone(),
                            command: self.command,
                            params: std::mem::take(&mut self.params),
                            replacement: Some((probe.candidate, probe.highest)),
                            preview: probe.preview,
                        }));
                    }
                }
                return Ok(None);
            }
            return match probe.encoder.step(records) {
                Ok(None) => Ok(None),
                Ok(Some(documents)) => {
                    probe.releasing = Some(documents);
                    Ok(None)
                }
                Err(error) if probe.encoder.size_limit_exceeded() => Err(CommandError::CapExceeded(error)),
                Err(error) => Err(CommandError::InvalidParams(error)),
            };
        }
        let (candidate, preview) = build_pair_class_candidate(self.source.project(), self.revision, self.command, &self.params)?;
        let Some(next) = candidate else {
            return Ok(Some(PreparedPairClassEdit {
                source: self.source.clone(),
                command: self.command,
                params: std::mem::take(&mut self.params),
                replacement: None,
                preview,
            }));
        };
        let original = self.source.project();
        let preparation = if !original.has_sheet_occurrences() {
            OccurrencePreparation::for_legacy(next, preview)
        } else {
            next.carry_net_proof_after_pair_class_edit(original);
            OccurrencePreparation::for_adopted(next, preview)
        };
        self.occurrences = Some(Box::new(preparation.map_err(CommandError::InvalidParams)?));
        Ok(None)
    }

    /// Headless calls have no editor frame budget or request lease to protect.
    fn finish(mut self) -> Result<PreparedPairClassEdit, CommandError> {
        while !self.step(256) {}
        self.take_result()?.ok_or_else(|| CommandError::Unavailable("Pair-class preparation ended without a result.".into()))
    }
}

/// Resolve a copper ID in the current board's sorted stackup catalog. Drawing layers cannot be copper.
fn current_copper(project: &Project, id: Uuid) -> bool {
    project.board_setup().is_some_and(|setup| {
        let layers = setup.layers();
        layers.binary_search_by_key(&id, |layer| layer.id).is_ok_and(|i| layers[i].purpose == crate::board::setup::LayerPurpose::Copper)
    })
}

/// Build and validate a pair-class catalog replacement or removal against one immutable snapshot.
fn build_pair_class_candidate(project: &Project, revision: u64, command: &str, params: &Value) -> Result<(Option<Project>, Value), CommandError> {
    let id = optional_id(params, "class")?.ok_or_else(|| CommandError::InvalidParams("Missing pair class ID.".into()))?;
    let mut catalog = (*project.net_classes).clone();
    let before = catalog.pair_classes.binary_search_by_key(&id, |class| class.id).ok().and_then(|index| catalog.pair_classes.get(index)).cloned();
    let after = if command == REMOVE_PAIR_CLASS {
        if before.is_none() {
            return Err(CommandError::NotFound("Unknown pair class.".into()));
        }
        None
    } else {
        if before.is_none() && catalog.pair_classes.len() == MAX_CLASSES {
            return Err(CommandError::CapExceeded("Pair-class catalog is full.".into()));
        }
        let name = params["name"].as_str().ok_or_else(|| CommandError::InvalidParams("Missing pair class name.".into()))?;
        validate_name(name).map_err(CommandError::InvalidParams)?;
        let net_class = optional_id(params, "net_class")?;
        if net_class.is_some_and(|id| catalog.get(id).is_none()) {
            return Err(CommandError::NotFound("Unknown referenced net class.".into()));
        }
        let mut pairs = parse_members(&params["pairs"])?;
        pairs.sort_unstable();
        let layers = params.get("layers").map(parse_layers).transpose()?.unwrap_or_default();
        // A native record may retain a historical layer. Only an unchanged row may be
        // carried forward without a current copper target; never rebind it by display name.
        if layers.iter().any(|(id, row)| !current_copper(project, *id) && before.as_ref().and_then(|class| class.layers.get(id)) != Some(row)) {
            return Err(CommandError::InvalidParams("A new or changed override requires a current copper layer.".into()));
        }
        Some(PairClass {
            id,
            name: name.into(),
            priority: integer(&params["priority"])
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| CommandError::InvalidParams("Priority must fit an unsigned 32-bit integer.".into()))?,
            net_class,
            gap_nm: integer(&params["gap_nm"]),
            width_nm: integer(&params["width_nm"]),
            neck_gap_nm: integer(&params["neck_gap_nm"]),
            neck_width_nm: integer(&params["neck_width_nm"]),
            neck_max_length_nm: integer(&params["neck_max_length_nm"]),
            layers,
            max_uncoupled_nm: integer(&params["max_uncoupled_nm"]),
            max_skew_nm: integer(&params["max_skew_nm"]),
            pairs,
        })
    };
    let change = json!({"revision":revision,"pair_class_change":{"before":before,"after":after,"changed":before != after}});
    if before == after {
        return Ok((None, change));
    }
    // Replace by identity and restore canonical order; the catalog holds at most MAX_CLASSES entries.
    catalog.pair_classes.retain(|class| class.id != id);
    if let Some(class) = after {
        catalog.pair_classes.push(class);
        catalog.pair_classes.sort_unstable_by_key(|class| class.id);
    }
    if catalog.pair_classes.iter().map(|class| class.pairs.len()).sum::<usize>() > MAX_MEMBERSHIPS {
        return Err(CommandError::CapExceeded("Pair-class membership total exceeds 8192 entries.".into()));
    }
    catalog.select_pair_format();
    catalog.validate().map_err(CommandError::InvalidParams)?;
    let mut next = project.clone();
    next.net_classes = Arc::new(catalog);
    next.validate_pair_memberships().map_err(CommandError::NotFound)?;
    Ok((Some(next), change))
}

impl Session {
    /// Validate command admission and retain only a shared snapshot and a small request.
    /// Neither general edit preparation nor native document encoding runs on admission.
    ///
    /// # Errors
    /// A read-only scope, stale revision, unavailable project or malformed parameters reject admission.
    pub fn prepare_pair_class_edit(&self, command: &str, params: &Value) -> Result<PairClassEditJob, CommandError> {
        self.authorize_command(command)?;
        self.refuse_stale(command, params)?;
        if !is_pair_class_edit(command) {
            return Err(CommandError::InvalidParams("Command does not edit a differential pair class.".into()));
        }
        self.validate_project_command(command, params)?;
        self.check_revision(params)?;
        let source = PairEditSource::capture(self)?;
        let command = crate::command(command).ok_or_else(|| CommandError::Unknown(command.into()))?.id;
        Ok(PairClassEditJob {
            source,
            occurrences: None,
            occurrence_work: 0,
            revision: self.revision(),
            command,
            params: params.clone(),
            probe: None,
            result: None,
            done: false,
        })
    }

    /// Recheck one prepared pair-class edit and either return its dry-run preview or publish it.
    /// A live host must also recheck its request lease and UI policy, and obtain its commit
    /// grant immediately before calling this method for an effectful edit.
    ///
    /// # Errors
    /// A read-only scope returns `OutOfScope`; an edit prepared from another session or obsolete snapshot returns `StaleRevision`.
    pub fn complete_pair_class_edit(&mut self, prepared: PreparedPairClassEdit, inspect: bool) -> Result<Value, CommandError> {
        self.complete_pair_class_edit_with_reply_check(prepared, inspect, |_| Ok(()))
    }

    /// Complete a prepared pair-class edit as [`Self::complete_pair_class_edit`] does, but hand the
    /// complete reply (the preview, the project inspection, or only the revision when `inspect` is
    /// false) to `check_reply` first. A refusal returns its error and leaves the project, revision,
    /// Undo/Redo and the edit observer untouched.
    ///
    /// # Errors
    /// As [`Self::complete_pair_class_edit`], plus any refusal from `check_reply`.
    pub fn complete_pair_class_edit_with_reply_check<E: From<CommandError>>(
        &mut self,
        prepared: PreparedPairClassEdit,
        inspect: bool,
        check_reply: impl FnOnce(&Value) -> Result<(), E>,
    ) -> Result<Value, E> {
        self.authorize_command(prepared.command)?;
        if !prepared.source.is_current(self) {
            return Err(CommandError::StaleRevision { current: self.revision() }.into());
        }
        if prepared.params["dry_run"].as_bool() == Some(true) {
            check_reply(&prepared.preview)?;
            return Ok(prepared.preview);
        }
        let revision = self.revision();
        let mut reply = None;
        let check = |session: &Self| -> Result<(), E> {
            let value = if inspect { session.inspect() } else { json!({"revision":session.revision()}) };
            check_reply(&value)?;
            reply = Some(value);
            Ok(())
        };
        if let Some((candidate, highest)) = prepared.replacement {
            self.publish_change_checked(candidate, highest, check)?;
        } else {
            check(self)?;
        }
        if self.revision() != revision {
            self.report_committed(prepared.command, &prepared.params);
        }
        reply.ok_or_else(|| CommandError::Unavailable("The pair-class edit produced no reply.".into()).into())
    }

    /// Validate and describe a pair-class edit through the exact same path as apply, without publishing.
    pub(crate) fn preview_pair_class_edit(&self, command: &str, params: &Value) -> Result<Value, CommandError> {
        Ok(self.prepare_pair_class_edit(command, params)?.finish()?.preview)
    }

    /// Preserve the ordinary synchronous headless API and its observer owned by `Session::apply`.
    pub(crate) fn edit_pair_class(&mut self, command: &str, params: &Value) -> Result<(), CommandError> {
        let prepared = self.prepare_pair_class_edit(command, params)?.finish()?;
        if prepared.params["dry_run"].as_bool() != Some(true)
            && let Some((candidate, highest)) = prepared.replacement
        {
            self.publish_validated_snapshot(candidate, highest);
        }
        Ok(())
    }

    /// Resolve the selected relationship only. Members keep their separate net-class rules;
    /// references are reported, never assigned or treated as routing instructions.
    pub(crate) fn resolve_pair_classes(&self, params: &Value) -> Result<Value, CommandError> {
        self.check_revision(params)?;
        let project = self.open_project()?;
        let id = optional_id(params, "pair")?.ok_or_else(|| CommandError::InvalidParams("Missing pair ID.".into()))?;
        if project.differential_pairs().binary_search_by_key(&id, |pair| pair.id).is_err() {
            return Err(CommandError::NotFound("Unknown differential pair.".into()));
        }
        let mut classes: Vec<_> = project.net_classes.pair_classes.iter().filter(|class| class.pairs.binary_search(&id).is_ok()).collect();
        classes.sort_by_key(|class| (Reverse(class.priority), class.id));
        let layer = optional_id(params, "layer")?;
        let board = project.boards().next();
        if layer.is_some_and(|id| board.is_none() || !current_copper(project, id)) {
            return Err(CommandError::InvalidParams("Select an unambiguous current copper layer.".into()));
        }
        let board_defaults = board.filter(|_| layer.is_some() || project.board_target().is_some()).map_or(PairDimensions::default(), |board| {
            let values = board.effective_rules().values;
            PairDimensions { gap_nm: Some(values.clearance_nm), width_nm: Some(values.preferred_track_width_nm), ..PairDimensions::default() }
        });
        let ctx = PairResolutionContext {
            layer,
            board_defaults,
            from_endpoint_nm: integer(&params["from_endpoint_nm"]),
            pair_override: params.get("pair_override").map(parse_dimensions).transpose()?,
            ..PairResolutionContext::default()
        };
        let rule_revision = self.revision();
        let mut resolution = resolve_dimensions(&classes, &project.net_classes, &ctx);
        resolution["pair"] = json!(id);
        resolution["classes"] = json!(classes);
        resolution["max_uncoupled_nm"] = dimension(&classes, |class| class.max_uncoupled_nm, false);
        resolution["max_skew_nm"] = dimension(&classes, |class| class.max_skew_nm, false);
        resolution["rule_revision"] = json!(rule_revision);
        resolution["stale"] = json!(params["result_revision"].as_u64().is_some_and(|prior| prior != rule_revision));
        Ok(json!({"revision":rule_revision,"pair_class_resolution":resolution}))
    }
}
