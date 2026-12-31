//! Explain which scoped design rules apply, combine, conflict or are rejected for one target.
//!
//! Shares the exact ranking, tie-policy and cross-property conflict core with
//! [`Project::resolve_design_rule_for`] so `rules.explain` and `rules.inspect` never disagree.
//! Never fabricates a single winner where constraints combine; rule UUID order stabilizes
//! presentation only and never decides engineering outcomes.
use super::{
    CommandError, Conflict, LayerGroup, Level, Mode, ObjectKind, Project, Property, RULE_KINDS, Rule, Scope, Session, TiePolicy, TieWarning, Uuid,
    Value, json,
    resolve::{Context, combine, resolve_groups, rule_rank},
};
use crate::{
    board::{setup::LayerPurpose, track::CopperMembership, view::CopperLayers},
    net_classes::ContributionStatus,
    schematic::Point,
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

/// Stable command ID for explaining scoped rules in both MCP and the Properties inspector.
pub const EXPLAIN: &str = "rules.explain";

/// Whether an addressed object's net is persistent, derived (not yet persisted), board-local
/// (authored on the board without a persistent schematic identity), or unassigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetState {
    Persistent,
    Derived,
    Local,
    Unassigned,
}

/// How the addressed target was resolved before evaluating scoped rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExplainTarget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_kind: Option<ObjectKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<Uuid>,
    pub net_state: NetState,
    pub net_classes: Vec<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_instance: Option<String>,
    pub part_groups: Vec<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<Uuid>,
    pub layer_groups: Vec<LayerGroup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Point>,
}

/// Where a rule's dimensional value comes from: inline or a shared named rule set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleSource {
    Inline,
    RuleSet { id: Uuid, revision: u32, name: String },
}

/// One rule whose value actively defines the effective bound or agreed preference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActiveRule {
    pub id: Uuid,
    pub revision: u32,
    pub name: String,
    pub value_nm: i64,
    pub source: RuleSource,
}

/// Layer specificity tier of a rule scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerScopeKind {
    All,
    LayerGroup,
    Layer,
}

impl LayerScopeKind {
    fn of(scope: &Scope) -> Self {
        if scope.layer.is_some() {
            Self::Layer
        } else if scope.layer_group.is_some() {
            Self::LayerGroup
        } else {
            Self::All
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::All => "all layers",
            Self::LayerGroup => "layer group",
            Self::Layer => "layer",
        }
    }
}

/// High-level disposition of one candidate rule for a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Applied,
    Rejected,
}

/// Detailed participation status of one rule in an explanation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// Defines the effective bound or supplies an agreed highest-ranked preference.
    Active,
    /// Equally ranked hard-limit rule whose value is weaker than the effective bound.
    LessRestrictive,
    /// Top-ranked rule participating in an unresolved conflict.
    Conflicting,
    /// Top-ranked authored rule whose effective bound is unresolved because derived sizing is inconclusive.
    Unresolved,
    /// Matches scope and mode, but loses to a strictly higher-ranked rule.
    Outranked,
    /// Matches scope, but disabled in the requested check mode.
    Disabled,
    /// Scope does not match the addressed target (only included when `include_non_matching` is true).
    NotMatching,
}

impl EntryStatus {
    const fn sort_bucket(self) -> u8 {
        match self {
            Self::Active => 0,
            Self::Conflicting => 1,
            Self::Unresolved => 2,
            Self::LessRestrictive => 3,
            Self::Outranked => 4,
            Self::Disabled => 5,
            Self::NotMatching => 6,
        }
    }
}

/// Strict precedence axis that outranked a matching enabled rule. Rule UUID is never an axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutrankedBy {
    Level,
    Layer,
    Priority,
}

/// One scope term that failed to match the addressed target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MismatchTerm {
    ClassPair,
    Board,
    Net,
    NetClass,
    PartGroup,
    Layer,
    LayerGroup,
    ObjectKind,
    Region,
}

impl MismatchTerm {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ClassPair => "class_pair",
            Self::Board => "board",
            Self::Net => "net",
            Self::NetClass => "net_class",
            Self::PartGroup => "part_group",
            Self::Layer => "layer",
            Self::LayerGroup => "layer_group",
            Self::ObjectKind => "object_kind",
            Self::Region => "region",
        }
    }
}

/// One candidate rule shown in a kind's explanation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ExplainEntry {
    pub id: Uuid,
    pub revision: u32,
    pub name: String,
    pub source: RuleSource,
    pub level: Level,
    pub layer_scope: LayerScopeKind,
    pub priority: u32,
    pub value_nm: i64,
    pub outcome: Outcome,
    pub status: EntryStatus,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outranked_by: Option<OutrankedBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mismatches: Option<Vec<MismatchTerm>>,
}

/// Resolution state of one rule kind for the addressed target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KindStatus {
    Resolved,
    Conflict,
    Unresolved,
    NoRule,
}

/// Provenance and reason for a rule of another kind participating in a cross-property conflict.
/// Included on [`KindExplanation::related_rules`] so filtering by `kind` never hides the source,
/// set revision, display name or explanation of the conflicting counterpart rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RelatedRule {
    pub id: Uuid,
    pub revision: u32,
    pub name: String,
    pub kind: Property,
    pub source: RuleSource,
    pub level: Level,
    pub layer_scope: LayerScopeKind,
    pub priority: u32,
    pub value_nm: i64,
    pub status: ContributionStatus,
    pub reason: String,
}

/// A scope dimension omitted from the query while matching enabled rules constrain it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnevaluatedDimension {
    Layer,
    Region,
}

/// Summary of rules that could not be evaluated because the query omitted a scope dimension
/// (for example a through via without an explicit `layer`, or a track without an explicit `at`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnevaluatedScopeDimension {
    pub dimension: UnevaluatedDimension,
    pub rule_count: usize,
    pub kinds: Vec<Property>,
    pub reason: String,
}

/// Current-based minimum track width constraint relevant to `preferred_track_width_nm`.
/// Retains the shared `derived` report (including its `source`, `status`, and sizing inputs)
/// without fabricating a rule ID or mutating the preferred value.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RelatedDerivedConstraint {
    pub kind: Property,
    pub binding: bool,
    pub reason: String,
    pub derived: Value,
}

/// Complete explanation for one design-rule kind.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct KindExplanation {
    pub kind: Property,
    pub policy: TiePolicy,
    pub level: Option<Level>,
    pub effective_value_nm: Option<i64>,
    pub status: KindStatus,
    /// True when multiple top-ranked rules participate in the outcome; never fabricates a single winner.
    pub combining: bool,
    /// Every rule whose value defines `effective_value_nm` (ascending UUID order for presentation only).
    pub active_rules: Vec<ActiveRule>,
    /// All relevant rules for this kind in presentation order (status, rank descending, UUID ascending).
    pub entries: Vec<ExplainEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<TieWarning>,
    pub conflicts: Vec<Conflict>,
    /// Deduplicated provenance and reasons for rules of other kinds cited in `conflicts`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_rules: Vec<RelatedRule>,
    /// Current-based minimum width calculation inputs and status when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived: Option<Value>,
    /// Current-based minimum width constraint relevant to `preferred_track_width_nm` (for example
    /// when a derived floor rejects a preference or requires a query layer to evaluate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_derived: Option<RelatedDerivedConstraint>,
}

/// Complete read-only rule explanation returned by `rules.explain`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Explanation {
    pub board: Uuid,
    pub mode: Mode,
    pub target: ExplainTarget,
    /// Count of pairwise `class_pair` rules not evaluated by single-object `rules.explain`.
    pub class_pair_rules_excluded: usize,
    /// Scope dimensions not supplied by the query that at least one enabled rule in scope constrains.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unevaluated_scope_dimensions: Vec<UnevaluatedScopeDimension>,
    pub kinds: Vec<KindExplanation>,
}

/// Validated inputs for [`Project::explain_design_rules`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplainRequest {
    pub board: Uuid,
    pub mode: Mode,
    pub object: Option<String>,
    pub net: Option<Uuid>,
    pub part_instance: Option<crate::part_groups::PartInstanceKey>,
    pub object_kind: Option<ObjectKind>,
    pub layer: Option<Uuid>,
    pub at: Option<Point>,
    pub kind: Option<Property>,
    pub include_non_matching: bool,
}

/// Validate a copper object address for `rules.explain`: non-nil UUID or `footprint-N:pad`.
pub(crate) fn valid_explain_object(value: &str) -> bool {
    if let Ok(id) = Uuid::parse_str(value) {
        return !id.is_nil();
    }
    let Some((footprint, pad)) = value.split_once(':') else {
        return false;
    };
    crate::schematic::wiring::parse_id(footprint, "footprint-").is_some() && crate::schematic::PinNumber::new(pad).is_some()
}

/// Schema of a copper object address accepted by `rules.explain`.
pub(crate) fn explain_object_schema() -> Value {
    json!({"anyOf":[
        crate::non_nil_uuid_schema(),
        {"type":"string","pattern":"^footprint-[1-9][0-9]*:[A-Za-z0-9_+\\-]{1,8}$"}
    ]})
}

/// Schema of one design-rule kind accepted by `rules.explain`.
pub(crate) fn rule_kind_schema() -> Value {
    let kinds: Vec<_> = RULE_KINDS.iter().map(|kind| kind.as_str()).collect();
    json!({"type":"string","enum":kinds})
}

/// Schema of one check mode accepted by `rules.explain`.
pub(crate) fn mode_schema() -> Value {
    json!({"type":"string","enum":["live","full"]})
}

/// Schema of one copper object kind accepted by `rules.explain`.
pub(crate) fn explain_object_kind_schema() -> Value {
    super::terms::object_kind_schema()
}

/// Validate a `kind` parameter against [`RULE_KINDS`].
pub(crate) fn valid_rule_kind(value: &Value) -> bool {
    value.as_str().is_some_and(|name| RULE_KINDS.iter().any(|kind| kind.as_str() == name))
}

/// Validate an `object_kind` parameter against [`ObjectKind::ALL`].
pub(crate) fn valid_object_kind(value: &Value) -> bool {
    value.as_str().is_some_and(|name| ObjectKind::ALL.iter().any(|kind| kind.as_str() == name))
}

/// Validate a `mode` parameter (`live` or `full`).
pub(crate) fn valid_mode(value: &Value) -> bool {
    matches!(value.as_str(), Some("live" | "full"))
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::Project => "project",
        Level::Board => "board",
        Level::Class => "class",
        Level::Net => "net",
    }
}

fn rule_source(source: Option<&super::RuleSet>) -> RuleSource {
    match source {
        Some(set) => RuleSource::RuleSet { id: set.id, revision: set.revision, name: set.name.clone() },
        None => RuleSource::Inline,
    }
}

fn format_derived_source(source: &Value) -> String {
    if let Some(net) = source.get("net").and_then(Value::as_str) {
        return format!("net {net}");
    }
    if let Some(classes) = source.get("net_classes").and_then(Value::as_array) {
        let ids: Vec<&str> = classes.iter().filter_map(Value::as_str).collect();
        return match ids.as_slice() {
            [only] => format!("net class {only}"),
            many if !many.is_empty() => format!("net classes {}", many.join(", ")),
            _ => "net class".to_owned(),
        };
    }
    "current sizing".to_owned()
}

fn scope_mismatches(context: &Context, scope: &Scope) -> Vec<MismatchTerm> {
    let mut mismatches = Vec::new();
    if scope.class_pair.is_some() {
        mismatches.push(MismatchTerm::ClassPair);
    }
    if scope.boards.as_ref().is_some_and(|ids| !ids.contains(&context.board)) {
        mismatches.push(MismatchTerm::Board);
    }
    if scope.nets.as_ref().is_some_and(|ids| context.net.is_none_or(|id| !ids.contains(&id))) {
        mismatches.push(MismatchTerm::Net);
    }
    if scope.net_classes.as_ref().is_some_and(|ids| !ids.iter().any(|id| context.classes.contains(id))) {
        mismatches.push(MismatchTerm::NetClass);
    }
    if scope.part_groups.as_ref().is_some_and(|ids| !ids.iter().any(|id| context.part_groups.contains(id))) {
        mismatches.push(MismatchTerm::PartGroup);
    }
    if !context.layer.layer_matches(scope) {
        mismatches.push(MismatchTerm::Layer);
    }
    if !context.layer.layer_group_matches(scope) {
        mismatches.push(MismatchTerm::LayerGroup);
    }
    if !context.terms.object_kind_matches(scope) {
        mismatches.push(MismatchTerm::ObjectKind);
    }
    if !context.terms.region_matches(scope) {
        mismatches.push(MismatchTerm::Region);
    }
    mismatches
}

/// Which cooperative snapshot cache preparation (if any) `rules.explain` needs before running
/// without rebuilding graphs, terminal indices or copper islands on the render thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainPrepKind {
    AuthorityOnly,
    FullCopper,
}

fn resolve_board_membership(
    project: &Project,
    authority: &crate::nets::BoardNetAuthority,
    membership: usize,
) -> Result<(Option<Uuid>, NetState), CommandError> {
    if project.board.local_nets.name(membership).is_some() {
        return Ok((None, NetState::Local));
    }
    match authority.resolve(membership) {
        crate::nets::ResolvedBoardMembership::Persistent(net) => Ok((Some(net), NetState::Persistent)),
        crate::nets::ResolvedBoardMembership::Derived => Ok((None, NetState::Derived)),
        crate::nets::ResolvedBoardMembership::Unassigned => Ok((None, NetState::Unassigned)),
        crate::nets::ResolvedBoardMembership::Unavailable(message) => Err(CommandError::Unavailable(message)),
        crate::nets::ResolvedBoardMembership::InvalidParams(message) => Err(CommandError::InvalidParams(message)),
    }
}

fn resolve_copper_membership(
    project: &Project,
    authority: &crate::nets::BoardNetAuthority,
    membership: CopperMembership,
) -> Result<(Option<Uuid>, NetState), CommandError> {
    match membership {
        CopperMembership::Assigned(member) => resolve_board_membership(project, authority, member),
        CopperMembership::Unassigned => Ok((None, NetState::Unassigned)),
        CopperMembership::Conflict => Err(CommandError::Unavailable(
            "Selected copper joins distinct intended nets. Resolve its connectivity before explaining net-scoped rules.".into(),
        )),
        CopperMembership::Unresolved => Err(CommandError::Unavailable(
            "The selected copper object belongs to an unresolved net assignment (inactive explicit via target).".into(),
        )),
    }
}

fn collect_unevaluated_dimensions(
    rules: &[std::sync::Arc<Rule>],
    context: &Context,
    notice_kinds: &BTreeSet<Property>,
) -> Vec<UnevaluatedScopeDimension> {
    let mut layer_count = 0usize;
    let mut layer_kinds = BTreeSet::new();
    let mut region_count = 0usize;
    let mut region_kinds = BTreeSet::new();

    for rule in rules {
        if !notice_kinds.contains(&rule.kind) || !context.mode.enables(rule.enabled) {
            continue;
        }
        if !rule.scope.matches(context.board, context.net, &context.classes, &context.part_groups) || !context.terms.object_kind_matches(&rule.scope)
        {
            continue;
        }
        if context.layer.layer().is_none()
            && (rule.scope.layer.is_some() || rule.scope.layer_group.is_some())
            && (context.terms.at().is_none() || context.terms.region_matches(&rule.scope))
        {
            layer_count += 1;
            layer_kinds.insert(rule.kind);
        }
        if context.terms.at().is_none() && rule.scope.regions.is_some() && (context.layer.layer().is_none() || context.layer.matches(&rule.scope)) {
            region_count += 1;
            region_kinds.insert(rule.kind);
        }
    }

    let mut result = Vec::new();
    if layer_count > 0 {
        result.push(UnevaluatedScopeDimension {
            dimension: UnevaluatedDimension::Layer,
            rule_count: layer_count,
            kinds: layer_kinds.into_iter().collect(),
            reason: format!("No query layer was supplied, so {layer_count} layer-scoped rule(s) were not evaluated."),
        });
    }
    if region_count > 0 {
        result.push(UnevaluatedScopeDimension {
            dimension: UnevaluatedDimension::Region,
            rule_count: region_count,
            kinds: region_kinds.into_iter().collect(),
            reason: format!("No query point (at) was supplied, so {region_count} region-scoped rule(s) were not evaluated."),
        });
    }
    result
}

fn related_rule_reason(rule: &Rule, value_nm: i64, status: ContributionStatus, conflict_message: &str) -> String {
    let level = level_label(rule.scope.level());
    let layer = LayerScopeKind::of(&rule.scope).label();
    let priority = rule.priority;
    let kind_name = rule.kind.as_str();
    match status {
        ContributionStatus::Active => format!(
            "Active {kind_name} constraint ({value_nm} nm) at {level} level ({layer}, priority {priority}) involved in conflict: {conflict_message}"
        ),
        ContributionStatus::LessRestrictive => format!(
            "Equally ranked {kind_name} rule ({value_nm} nm, less restrictive) at {level} level ({layer}, priority {priority}) alongside conflict: {conflict_message}"
        ),
        ContributionStatus::Conflicting => {
            format!("Conflicting {kind_name} rule ({value_nm} nm) at {level} level ({layer}, priority {priority}): {conflict_message}")
        }
        ContributionStatus::Overridden => format!(
            "Overridden {kind_name} rule ({value_nm} nm) at {level} level ({layer}, priority {priority}) alongside conflict: {conflict_message}"
        ),
    }
}

fn outranked_reason(rule: &Rule, top_rule: &Rule) -> (OutrankedBy, String) {
    let rule_level = rule.scope.level();
    let top_level = top_rule.scope.level();
    let rule_layer = LayerScopeKind::of(&rule.scope);
    let top_layer = LayerScopeKind::of(&top_rule.scope);
    if rule_level < top_level {
        (
            OutrankedBy::Level,
            format!(
                "Outranked by more specific {}-level rule(s) ({} < {}).",
                level_label(top_level),
                level_label(rule_level),
                level_label(top_level)
            ),
        )
    } else if rule.scope.layer_rank() < top_rule.scope.layer_rank() {
        (OutrankedBy::Layer, format!("Outranked by more specific {}-scoped rule(s) at {} level.", top_layer.label(), level_label(rule_level)))
    } else {
        (
            OutrankedBy::Priority,
            format!(
                "Outranked by higher-priority rule(s) (priority {} > {}) at {} level ({}).",
                top_rule.priority,
                rule.priority,
                level_label(rule_level),
                rule_layer.label()
            ),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn top_rank_reason(
    rule: &Rule,
    value_nm: i64,
    policy: TiePolicy,
    status: ContributionStatus,
    effective: Option<i64>,
    combined: Option<i64>,
    combining: bool,
    conflicts: &[Conflict],
) -> String {
    let level = level_label(rule.scope.level());
    let layer = LayerScopeKind::of(&rule.scope).label();
    let priority = rule.priority;
    match status {
        ContributionStatus::Active => {
            if !combining {
                format!("Sole highest-ranked rule at {level} level ({layer}, priority {priority}); sets effective value {value_nm} nm.")
            } else {
                match policy {
                    TiePolicy::StricterMinimum => {
                        format!(
                            "Combines at {level} level ({layer}, priority {priority}) under stricter_minimum; sets effective minimum {value_nm} nm."
                        )
                    }
                    TiePolicy::StricterMaximum => {
                        format!(
                            "Combines at {level} level ({layer}, priority {priority}) under stricter_maximum; sets effective maximum {value_nm} nm."
                        )
                    }
                    TiePolicy::MustAgree => {
                        format!(
                            "Agrees with equally ranked rules at {level} level ({layer}, priority {priority}) under must_agree; sets effective value {value_nm} nm."
                        )
                    }
                    TiePolicy::IntersectAllowedSet => {
                        format!("Combines at {level} level ({layer}, priority {priority}) under intersect_allowed_set.")
                    }
                }
            }
        }
        ContributionStatus::LessRestrictive => {
            if let (Some(eff), Some(comb)) = (effective, combined)
                && eff > comb
                && policy == TiePolicy::StricterMinimum
            {
                return format!(
                    "Authored minimum ({value_nm} nm) at {level} level ({layer}, priority {priority}) is less restrictive than the effective {eff} nm minimum from current-based width sizing."
                );
            }
            let target = effective.or(combined).unwrap_or(value_nm);
            let qualifier = if effective.is_some() { "effective" } else { "combined conflicting" };
            match policy {
                TiePolicy::StricterMinimum => format!(
                    "Equally ranked at {level} level ({layer}, priority {priority}), but {value_nm} nm is less restrictive than the {qualifier} {target} nm minimum."
                ),
                TiePolicy::StricterMaximum => format!(
                    "Equally ranked at {level} level ({layer}, priority {priority}), but {value_nm} nm is less restrictive than the {qualifier} {target} nm maximum."
                ),
                TiePolicy::IntersectAllowedSet | TiePolicy::MustAgree => {
                    format!("Equally ranked at {level} level ({layer}, priority {priority}), but superseded by the {qualifier} value {target} nm.")
                }
            }
        }
        ContributionStatus::Conflicting => {
            if conflicts.iter().any(|conflict| conflict.policy == Some(TiePolicy::MustAgree)) {
                format!("Equally ranked preferences disagree at {level} level ({layer}, priority {priority}); raise one rule's priority to choose.")
            } else if let Some(conflict) = conflicts.first() {
                format!("Invalidated by cross-property conflict at {level} level ({layer}, priority {priority}): {}", conflict.message)
            } else {
                format!("Conflicting rule at {level} level ({layer}, priority {priority}).")
            }
        }
        ContributionStatus::Overridden => format!("Overridden at {level} level ({layer}, priority {priority})."),
    }
}

fn non_matching_reason(mismatches: &[MismatchTerm], disabled_in_mode: bool, mode: Mode) -> String {
    if mismatches == [MismatchTerm::ClassPair] {
        return "Pairwise class_pair clearance rule requires two objects; not evaluated by single-object rules.explain.".into();
    }
    let terms = mismatches.iter().map(|term| term.as_str()).collect::<Vec<_>>().join(", ");
    if disabled_in_mode {
        format!("Scope does not match target ({terms}) and rule is disabled in {} mode.", mode.as_str())
    } else {
        format!("Scope does not match target ({terms}).")
    }
}

impl Project {
    /// Which cooperative snapshot preparation (if any) `rules.explain` for `(board, object)` needs
    /// before running without rebuilding identity graphs, terminal indices, or copper islands.
    /// Returns `None` when the needed snapshot cache is already populated, for zones, or for
    /// unknown objects; never builds a terminal index.
    pub fn explain_prep_needed(&self, board: Uuid, object: &str) -> Option<ExplainPrepKind> {
        let view = self.boards().find(|view| view.target.board == board)?;
        if let Ok(id) = Uuid::parse_str(object) {
            let needs_copper =
                view.tracks().iter().any(|t| t.id == id) || view.arc_tracks().iter().any(|a| a.id == id) || view.vias().iter().any(|v| v.id == id);
            return (needs_copper && !self.has_cached_authored_copper()).then_some(ExplainPrepKind::FullCopper);
        }
        let (fp_id, pad_number) = object.split_once(':')?;
        let meta = view.pad_target_meta(fp_id, pad_number)?;
        if meta.has_projected_land || meta.has_pad_copper {
            (!self.has_cached_authored_copper()).then_some(ExplainPrepKind::FullCopper)
        } else {
            (!self.has_cached_board_net_authority()).then_some(ExplainPrepKind::AuthorityOnly)
        }
    }

    /// Explain which scoped design rules apply, combine, conflict or are rejected for one
    /// addressed copper object or explicit selector tuple without modifying the project.
    pub fn explain_design_rules(&self, request: &ExplainRequest) -> Result<Explanation, CommandError> {
        if let Some(kind) = request.kind {
            super::validate_kind(kind).map_err(CommandError::InvalidParams)?;
        }
        if request.object.is_some() && (request.net.is_some() || request.part_instance.is_some() || request.object_kind.is_some()) {
            return Err(CommandError::InvalidParams("Use either object or explicit net, part_instance and object_kind selectors, not both.".into()));
        }

        let (context, net_state, canonical_object) = if let Some(object) = request.object.as_deref() {
            if !valid_explain_object(object) {
                return Err(CommandError::InvalidParams("Expected a non-nil copper object UUID or footprint:pad address.".into()));
            }
            let view = self
                .boards()
                .find(|view| view.target.board == request.board)
                .ok_or_else(|| CommandError::NotFound(format!("Unknown board {}.", request.board)))?;
            // Validate caller-supplied layer and point first so unknown layers always report NotFound.
            if let Some(layer) = request.layer {
                super::layers::LayerContext::new(view.setup(), Some(layer))?;
            }
            if let Some(at) = request.at
                && !crate::wire::valid_point(&at)
            {
                return Err(CommandError::InvalidParams("Query point is out of range.".into()));
            }
            let (canonical_object, object_kind, layer, at, part_instance, net, net_state) = if let Ok(id) = Uuid::parse_str(object) {
                let canonical = id.to_string();
                if let Some(track) = view.tracks().iter().find(|track| track.id == id) {
                    if let Some(explicit) = request.layer
                        && explicit != track.layer
                    {
                        return Err(CommandError::InvalidParams("Layer does not match the addressed track.".into()));
                    }
                    let memberships = self.authored_copper_memberships(view)?;
                    let membership = memberships
                        .routed
                        .get(&id)
                        .copied()
                        .ok_or_else(|| CommandError::NotFound(format!("Unknown board copper object {canonical}.")))?;
                    let (net, net_state) = resolve_copper_membership(self, &memberships.authority, membership)?;
                    (canonical, ObjectKind::Track, Some(track.layer), request.at, None, net, net_state)
                } else if let Some(arc) = view.arc_tracks().iter().find(|arc| arc.id == id) {
                    if let Some(explicit) = request.layer
                        && explicit != arc.layer
                    {
                        return Err(CommandError::InvalidParams("Layer does not match the addressed arc.".into()));
                    }
                    let memberships = self.authored_copper_memberships(view)?;
                    let membership = memberships
                        .routed
                        .get(&id)
                        .copied()
                        .ok_or_else(|| CommandError::NotFound(format!("Unknown board copper object {canonical}.")))?;
                    let (net, net_state) = resolve_copper_membership(self, &memberships.authority, membership)?;
                    (canonical, ObjectKind::Arc, Some(arc.layer), request.at, None, net, net_state)
                } else if let Some(via) = view.vias().iter().find(|via| via.id == id) {
                    if let Some(explicit) = request.layer {
                        let is_copper =
                            view.setup().is_some_and(|setup| setup.layers().iter().any(|l| l.id == explicit && l.purpose == LayerPurpose::Copper));
                        if !is_copper || via.span.as_ref().is_some_and(|span| !span.covers(explicit)) {
                            return Err(CommandError::InvalidParams("Layer is outside the addressed via's copper span.".into()));
                        }
                    }
                    let memberships = self.authored_copper_memberships(view)?;
                    let membership = memberships
                        .routed
                        .get(&id)
                        .copied()
                        .ok_or_else(|| CommandError::NotFound(format!("Unknown board copper object {canonical}.")))?;
                    let (net, net_state) = resolve_copper_membership(self, &memberships.authority, membership)?;
                    (canonical, ObjectKind::Via, request.layer, request.at.or(Some(via.at)), None, net, net_state)
                } else if let Some(zone) = view.zones().iter().find(|zone| zone.id == id) {
                    if let Some(explicit) = request.layer
                        && !zone.layers.contains(&explicit)
                    {
                        return Err(CommandError::InvalidParams("Layer is not occupied by the addressed zone.".into()));
                    }
                    let inferred = (zone.layers.len() == 1).then(|| zone.layers[0]);
                    (canonical, ObjectKind::Zone, request.layer.or(inferred), request.at, None, Some(zone.net), NetState::Persistent)
                } else {
                    return Err(CommandError::NotFound(format!("Unknown board copper object {canonical}.")));
                }
            } else {
                let (fp_id, pad_number) = object
                    .split_once(':')
                    .ok_or_else(|| CommandError::InvalidParams("Expected a non-nil copper object UUID or footprint:pad address.".into()))?;
                let meta = view
                    .pad_target_meta(fp_id, pad_number)
                    .ok_or_else(|| CommandError::NotFound(format!("Unknown board copper object {object}.")))?;
                let layer = match &meta.copper_layers {
                    Some(CopperLayers::Resolved { layers, .. }) => {
                        if let Some(explicit) = request.layer
                            && !layers.contains(&explicit)
                        {
                            return Err(CommandError::InvalidParams("Layer is not occupied by the addressed pad.".into()));
                        }
                        request.layer.or_else(|| (layers.len() == 1).then(|| layers[0]))
                    }
                    Some(CopperLayers::Unconfigured { .. }) | None => request.layer,
                };
                let part_instance = meta.component.filter(|key| self.has_part_instance(*key));
                let (net, net_state) = if meta.has_projected_land || meta.has_pad_copper {
                    let memberships = self.authored_copper_memberships(view)?;
                    let authority = &memberships.authority;
                    match memberships.pads.get(&(fp_id.to_owned(), pad_number.to_owned())).copied() {
                        Some(membership) => resolve_copper_membership(self, authority, membership)?,
                        None => match view.pad_own_membership(authority, fp_id, pad_number) {
                            Some(membership) => resolve_board_membership(self, authority, membership)?,
                            None => (None, NetState::Unassigned),
                        },
                    }
                } else {
                    let authority = self.board_net_authority();
                    match view.pad_own_membership(&authority, fp_id, pad_number) {
                        Some(membership) => resolve_board_membership(self, &authority, membership)?,
                        None => (None, NetState::Unassigned),
                    }
                };
                (object.to_owned(), ObjectKind::Pad, layer, request.at.or(Some(meta.center)), part_instance, net, net_state)
            };
            let context = self.build_rule_context(request.board, net, part_instance, layer, Some(object_kind), at, request.mode)?;
            (context, net_state, Some(canonical_object))
        } else {
            let context = self.build_rule_context(
                request.board,
                request.net,
                request.part_instance,
                request.layer,
                request.object_kind,
                request.at,
                request.mode,
            )?;
            let net_state = if request.net.is_some() { NetState::Persistent } else { NetState::Unassigned };
            (context, net_state, None)
        };

        let top_groups = self.collect_top_groups(&context)?;
        let class_pair_rules_excluded = self.design_rules().iter().filter(|rule| rule.scope.class_pair.is_some()).count();
        let requested_kinds: Vec<Property> = request.kind.map_or_else(|| RULE_KINDS.to_vec(), |kind| vec![kind]);
        let notice_kinds: BTreeSet<Property> = requested_kinds.iter().copied().flat_map(crate::net_classes::relationship_operands).collect();
        let unevaluated_scope_dimensions = collect_unevaluated_dimensions(self.design_rules(), &context, &notice_kinds);

        let mut kinds = Vec::with_capacity(requested_kinds.len());
        for kind in requested_kinds {
            let (sizing, floor) = self.width_sizing_for(&context, kind);
            let resolution = resolve_groups(&top_groups, kind, floor);
            let policy = kind.tie_policy();
            let top = top_groups.get(&kind);
            let combined_value_nm = top.and_then(|group| combine(kind, group)).map(|input| input.value_nm);
            let authored_value_nm = resolution.value_nm;
            let (effective_value_nm, derived) = match sizing {
                Some((width, report)) => (width.map(|w| authored_value_nm.map_or(w, |a| a.max(w))), Some(report)),
                None => (authored_value_nm, None),
            };
            let derived_inconclusive = derived.is_some() && effective_value_nm.is_none();
            let combining = top.is_some_and(|group| group.len() > 1);
            let status = if effective_value_nm.is_some() {
                KindStatus::Resolved
            } else if top.is_some() && resolution.winner.is_none() {
                KindStatus::Conflict
            } else if derived.is_some() {
                KindStatus::Unresolved
            } else {
                KindStatus::NoRule
            };
            let active_rules: Vec<ActiveRule> = match (top, effective_value_nm) {
                (Some(group), Some(eff)) => group
                    .iter()
                    .filter(|input| input.value_nm == eff)
                    .map(|input| ActiveRule {
                        id: input.rule.id,
                        revision: input.rule.revision,
                        name: input.rule.name.clone(),
                        value_nm: input.value_nm,
                        source: rule_source(input.source),
                    })
                    .collect(),
                _ => Vec::new(),
            };

            let top_rule = top.and_then(|group| group.first().map(|input| input.rule));
            let top_rank = top_rule.map(rule_rank);
            let mut entries_with_rank: Vec<(u8, Reverse<super::resolve::Rank>, Uuid, ExplainEntry)> = Vec::new();
            for rule in self.design_rules().iter().filter(|rule| rule.kind == kind) {
                let (value_nm, source) = self.design_rules.dimension(rule)?;
                let source = rule_source(source.map(AsRef::as_ref));
                let mismatches = scope_mismatches(&context, &rule.scope);
                let enabled = context.mode.enables(rule.enabled);
                let rank = rule_rank(rule);
                let layer_scope = LayerScopeKind::of(&rule.scope);

                let (outcome, entry_status, reason, outranked_by, reported_mismatches) = if !mismatches.is_empty() {
                    if !request.include_non_matching {
                        continue;
                    }
                    let reason = non_matching_reason(&mismatches, !enabled, context.mode);
                    (Outcome::Rejected, EntryStatus::NotMatching, reason, None, Some(mismatches))
                } else if !enabled {
                    (
                        Outcome::Rejected,
                        EntryStatus::Disabled,
                        format!("Matches target scope, but disabled in {} mode.", context.mode.as_str()),
                        None,
                        None,
                    )
                } else if let (Some(best_rank), Some(best_rule)) = (top_rank, top_rule)
                    && rank < best_rank
                {
                    let (axis, reason) = outranked_reason(rule, best_rule);
                    (Outcome::Rejected, EntryStatus::Outranked, reason, Some(axis), None)
                } else if derived_inconclusive && resolution.winner.is_some() {
                    let derived_status = derived.as_ref().and_then(|report| report["status"].as_str()).unwrap_or("unresolved");
                    let level = level_label(rule.scope.level());
                    let layer = LayerScopeKind::of(&rule.scope).label();
                    let priority = rule.priority;
                    if policy.contribution_status(value_nm, combined_value_nm) == ContributionStatus::LessRestrictive {
                        let authored = combined_value_nm.unwrap_or(value_nm);
                        (
                            Outcome::Rejected,
                            EntryStatus::LessRestrictive,
                            format!(
                                "Equally ranked at {level} level ({layer}, priority {priority}), but {value_nm} nm is less restrictive than the authored {authored} nm minimum (effective width is unresolved due to current-based sizing: {derived_status})."
                            ),
                            None,
                            None,
                        )
                    } else {
                        (
                            Outcome::Rejected,
                            EntryStatus::Unresolved,
                            format!(
                                "Highest-ranked authored minimum ({value_nm} nm) at {level} level ({layer}, priority {priority}), but effective width is unresolved because current-based sizing reported {derived_status}."
                            ),
                            None,
                            None,
                        )
                    }
                } else {
                    let contrib = match (effective_value_nm, combined_value_nm) {
                        (Some(eff), _) => policy.contribution_status(value_nm, Some(eff)),
                        (None, Some(combined)) => match policy.contribution_status(value_nm, Some(combined)) {
                            ContributionStatus::Active => ContributionStatus::Conflicting,
                            other => other,
                        },
                        (None, None) => ContributionStatus::Conflicting,
                    };
                    let (outcome, entry_status) = match contrib {
                        ContributionStatus::Active => (Outcome::Applied, EntryStatus::Active),
                        ContributionStatus::LessRestrictive => (Outcome::Rejected, EntryStatus::LessRestrictive),
                        ContributionStatus::Conflicting => (Outcome::Rejected, EntryStatus::Conflicting),
                        ContributionStatus::Overridden => (Outcome::Rejected, EntryStatus::Outranked),
                    };
                    let reason =
                        top_rank_reason(rule, value_nm, policy, contrib, effective_value_nm, combined_value_nm, combining, &resolution.conflicts);
                    (outcome, entry_status, reason, None, None)
                };

                entries_with_rank.push((
                    entry_status.sort_bucket(),
                    Reverse(rank),
                    rule.id,
                    ExplainEntry {
                        id: rule.id,
                        revision: rule.revision,
                        name: rule.name.clone(),
                        source,
                        level: rule.scope.level(),
                        layer_scope,
                        priority: rule.priority,
                        value_nm,
                        outcome,
                        status: entry_status,
                        reason,
                        outranked_by,
                        mismatches: reported_mismatches,
                    },
                ));
            }
            entries_with_rank.sort_by_key(|(bucket, rank, id, _)| (*bucket, *rank, *id));
            let entries = entries_with_rank.into_iter().map(|(_, _, _, entry)| entry).collect();

            // Collect deduplicated provenance & reasons for any rules of OTHER kinds cited in `conflicts`,
            // so filtering by `kind` never drops the source set, name or explanation of a conflicting counterpart.
            let mut related_map: BTreeMap<(Property, Uuid), RelatedRule> = BTreeMap::new();
            for conflict in &resolution.conflicts {
                for contributor in &conflict.contributors {
                    if contributor.kind == kind {
                        continue;
                    }
                    let key = (contributor.kind, contributor.id);
                    if related_map.contains_key(&key) {
                        continue;
                    }
                    if let Some(input) = top_groups.get(&contributor.kind).and_then(|group| group.iter().find(|i| i.rule.id == contributor.id)) {
                        let rule = input.rule;
                        related_map.insert(
                            key,
                            RelatedRule {
                                id: rule.id,
                                revision: rule.revision,
                                name: rule.name.clone(),
                                kind: rule.kind,
                                source: rule_source(input.source),
                                level: rule.scope.level(),
                                layer_scope: LayerScopeKind::of(&rule.scope),
                                priority: rule.priority,
                                value_nm: input.value_nm,
                                status: contributor.status,
                                reason: related_rule_reason(rule, input.value_nm, contributor.status, conflict.message),
                            },
                        );
                    }
                }
            }
            let related_rules: Vec<RelatedRule> = related_map.into_values().collect();
            let related_derived = if kind == Property::PreferredTrackWidthNm && top.is_some() {
                self.width_target_for(&context).map(|(width, report)| {
                    let owner = format_derived_source(&report["source"]);
                    let min_conflict = resolution.conflicts.iter().any(|c| c.properties.contains(&Property::MinTrackWidthNm));
                    let authored_min = top_groups
                        .get(&Property::MinTrackWidthNm)
                        .and_then(|g| combine(Property::MinTrackWidthNm, g))
                        .map(|i| i.value_nm);
                    let (binding, reason) = match width {
                        Some(floor_nm) if min_conflict => {
                            let binding = authored_min.is_none_or(|m| floor_nm >= m);
                            let reason = match authored_min {
                                Some(authored) if floor_nm > authored => format!(
                                    "Current-based minimum track width ({floor_nm} nm from {owner}) exceeds both the authored minimum ({authored} nm) and this preference, rejecting the preferred width."
                                ),
                                Some(authored) if floor_nm == authored => format!(
                                    "Current-based minimum track width ({floor_nm} nm from {owner}) matches the authored minimum ({authored} nm) and exceeds this preference, rejecting the preferred width."
                                ),
                                Some(authored) => format!(
                                    "Current-based minimum track width ({floor_nm} nm from {owner}) is present, while a stricter authored minimum ({authored} nm) defines the binding floor."
                                ),
                                None => format!(
                                    "Current-based minimum track width ({floor_nm} nm from {owner}) exceeds this preference, rejecting the preferred width."
                                ),
                            };
                            (binding, reason)
                        }
                        Some(floor_nm) if effective_value_nm.is_none() => (
                            false,
                            format!(
                                "Current-based minimum track width ({floor_nm} nm from {owner}) applies as a hard floor; no single preferred width resolved."
                            ),
                        ),
                        Some(floor_nm) => (
                            false,
                            format!("Current-based minimum track width ({floor_nm} nm from {owner}) is satisfied by this preference."),
                        ),
                        None => {
                            let derived_status = report["status"].as_str().unwrap_or("unresolved");
                            let reason = if derived_status == "layer_required" {
                                format!(
                                    "Current-based minimum track width from {owner} requires a query layer to evaluate (layer_required) and could conflict with preferred track width."
                                )
                            } else {
                                format!(
                                    "Current-based minimum track width from {owner} could not be evaluated ({derived_status}) and could conflict with preferred track width."
                                )
                            };
                            (false, reason)
                        }
                    };
                    RelatedDerivedConstraint { kind: Property::MinTrackWidthNm, binding, reason, derived: report }
                })
            } else {
                None
            };

            kinds.push(KindExplanation {
                kind,
                policy,
                level: resolution.level,
                effective_value_nm,
                status,
                combining,
                active_rules,
                entries,
                warnings: resolution.warnings,
                conflicts: resolution.conflicts,
                related_rules,
                derived,
                related_derived,
            });
        }

        let target = ExplainTarget {
            object: canonical_object,
            object_kind: context.terms.object_kind(),
            net: context.net,
            net_state,
            net_classes: context.classes.into_iter().collect(),
            part_instance: context.part_instance.map(crate::part_groups::part_instance_address),
            part_groups: context.part_groups.into_iter().collect(),
            layer: context.layer.layer(),
            layer_groups: context.layer.groups().iter().copied().collect(),
            at: context.terms.at(),
        };

        Ok(Explanation { board: request.board, mode: request.mode, target, class_pair_rules_excluded, unevaluated_scope_dimensions, kinds })
    }
}

pub(crate) fn parse_explain_params(params: &Value) -> Result<ExplainRequest, CommandError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        board: Uuid,
        mode: String,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        object: Option<String>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        net: Option<Uuid>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        part_instance: Option<String>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        object_kind: Option<ObjectKind>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        layer: Option<Uuid>,
        #[serde(default, deserialize_with = "super::terms::parse_optional_point")]
        at: Option<Point>,
        #[serde(default, deserialize_with = "parse_optional_rule_kind")]
        kind: Option<Property>,
        #[serde(default, deserialize_with = "parse_optional_bool")]
        include_non_matching: Option<bool>,
    }
    let Raw { board, mode, object, net, part_instance, object_kind, layer, at, kind, include_non_matching } =
        super::object(params).map_err(|error| CommandError::InvalidParams(error.to_string()))?;
    let mode = match mode.as_str() {
        "live" => Mode::Live,
        "full" => Mode::Full,
        _ => return Err(CommandError::InvalidParams("Expected live or full.".into())),
    };
    if let Some(ref object) = object
        && !valid_explain_object(object)
    {
        return Err(CommandError::InvalidParams("Expected a non-nil copper object UUID or footprint:pad address.".into()));
    }
    let part_instance = part_instance
        .map(|address| {
            crate::part_groups::part_instance_key(&address).ok_or_else(|| {
                CommandError::InvalidParams(format!("Expected a part-instance ID such as {}.", crate::part_groups::part_instance_address(1)))
            })
        })
        .transpose()?;
    if layer == Some(Uuid::nil()) {
        return Err(CommandError::InvalidParams("Expected a non-nil layer UUID.".into()));
    }
    if let Some(point) = at
        && !crate::wire::valid_point(&point)
    {
        return Err(CommandError::InvalidParams("Query point is out of range.".into()));
    }
    if object.is_some() && (net.is_some() || part_instance.is_some() || object_kind.is_some()) {
        return Err(CommandError::InvalidParams("Use either object or explicit net, part_instance and object_kind selectors, not both.".into()));
    }
    Ok(ExplainRequest {
        board,
        mode,
        object,
        net,
        part_instance,
        object_kind,
        layer,
        at,
        kind,
        include_non_matching: include_non_matching.unwrap_or(false),
    })
}

fn parse_optional_rule_kind<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Property>, D::Error> {
    super::rule_kind(deserializer).map(Some)
}

fn parse_optional_bool<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

/// Cancellable, budgeted snapshot job for live deferred `rules.explain` execution.
///
/// Validates command authorization, staleness, and parameters on capture, then runs cooperative
/// board net authority / authored copper preparation and rule explanation off the editor UI thread.
pub struct ExplainJob {
    source: crate::board::work::Source,
    request: ExplainRequest,
    prep: Option<crate::board::track::AuthoredCopperPrep>,
    canceled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    result: Option<Result<Value, CommandError>>,
}

impl ExplainJob {
    /// Immutable publication authority checked by the live worker queue.
    pub fn source(&self) -> &crate::board::work::Source {
        &self.source
    }

    /// Coarse progress across cooperative preparation and rule evaluation.
    pub fn progress(&self) -> crate::board::work::Progress {
        if self.result.is_some() {
            crate::board::work::Progress { stage: "Explaining design rules", completed: 1, total: 1 }
        } else if self.prep.is_some() {
            crate::board::work::Progress { stage: "Preparing board copper for rules.explain", completed: 0, total: 2 }
        } else {
            crate::board::work::Progress { stage: "Explaining design rules", completed: 1, total: 2 }
        }
    }

    /// Shared cancellation flag observed between preparation slices and before evaluation.
    pub fn cancellation(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.canceled)
    }

    /// Advance cooperative preparation by at most `budget` units or compute the final explanation.
    /// Returns `true` when complete or canceled.
    pub fn step(&mut self, budget: usize) -> bool {
        if self.canceled.load(std::sync::atomic::Ordering::Acquire) {
            self.prep = None;
            return true;
        }
        if self.result.is_some() {
            return true;
        }
        if let Some(prep) = self.prep.as_mut() {
            if !prep.step(budget.max(1)) {
                return false;
            }
            self.prep = None;
            return false;
        }
        if self.canceled.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        let revision = self.source.revision();
        let response = self.source.snapshot.explain_design_rules(&self.request).map(|explanation| {
            let mut result = json!(explanation);
            result["revision"] = json!(revision);
            result
        });
        if !self.canceled.load(std::sync::atomic::Ordering::Acquire) {
            self.result = Some(response);
        }
        true
    }

    /// Take the completed command reply, or `None` if canceled before completion.
    pub fn take_result(&mut self) -> Option<Result<Value, CommandError>> {
        if self.canceled.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        self.result.take()
    }
}

impl Session {
    /// Capture a cancellable background job for `rules.explain`. Validates authorization,
    /// staleness, parameters, and board existence immediately; cooperative preparation and rule
    /// explanation run in [`ExplainJob::step`].
    pub fn design_rule_explain_job(&self, params: &Value) -> Result<ExplainJob, CommandError> {
        self.authorize_command(EXPLAIN)?;
        self.refuse_stale(EXPLAIN, params)?;
        self.validate_project_command(EXPLAIN, params)?;
        let request = parse_explain_params(params)?;
        let snapshot = self.snapshot().ok_or_else(|| CommandError::Unavailable("No project is open.".into()))?;
        let view = snapshot
            .boards()
            .find(|view| view.target.board == request.board)
            .ok_or_else(|| CommandError::NotFound(format!("Unknown board {}.", request.board)))?;
        let target = view.target;
        let effective = view.effective_rules();
        let prep = request.object.as_deref().and_then(|object| snapshot.explain_prep_needed(request.board, object)).map(|kind| match kind {
            ExplainPrepKind::AuthorityOnly => crate::board::track::AuthoredCopperPrep::new_authority_only(std::sync::Arc::clone(&snapshot), target),
            ExplainPrepKind::FullCopper => crate::board::track::AuthoredCopperPrep::new(std::sync::Arc::clone(&snapshot), target),
        });
        Ok(ExplainJob {
            source: crate::board::work::Source {
                fill_authority: snapshot.fill_authority(),
                fill_slot_stamp: None,
                snapshot,
                session: self.clearance_identity.clone(),
                opening: self.history_root_revision(),
                revision: self.revision(),
                target,
                effective,
            },
            request,
            prep,
            canceled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            result: None,
        })
    }

    /// Explain which scoped design rules apply, combine, conflict or are rejected for one target,
    /// without mutating the project, revision or undo history. Shared by MCP and Properties.
    pub(crate) fn design_rule_explain(&self, params: &Value) -> Result<Value, CommandError> {
        let project = self.open_project()?;
        let request = parse_explain_params(params)?;
        let explanation = project.explain_design_rules(&request)?;
        let mut result = json!(explanation);
        result["revision"] = json!(self.revision());
        Ok(result)
    }
}
