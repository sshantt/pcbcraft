//! Resolve a single dimension for one board object without editing the project.
use super::{CommandError, Level, ObjectKind, Project, Property, Rule, Scope, Uuid, Value, json};
use crate::{
    net_classes::{ContributionStatus, TiePolicy},
    schematic::Point,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Which enable flag participates in the lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Interactive checks.
    Live,
    /// Full design checks.
    Full,
}

impl Mode {
    /// Canonical wire spelling of this check mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Full => "full",
        }
    }

    /// Whether a rule's enabled flags include this check mode.
    pub(super) const fn enables(self, enabled: super::Enabled) -> bool {
        match self {
            Self::Live => enabled.live,
            Self::Full => enabled.full,
        }
    }
}

impl Scope {
    /// A unary lookup must match each present selector: the board, the object's net, any
    /// listed net class and any listed part group. A class-pair cell applies between two
    /// objects, not here. [`super::layers::LayerContext`] matches the layer terms.
    pub(super) fn matches(&self, board: Uuid, net: Option<Uuid>, classes: &BTreeSet<Uuid>, part_groups: &BTreeSet<Uuid>) -> bool {
        self.class_pair.is_none()
            && self.boards.as_ref().is_none_or(|ids| ids.contains(&board))
            && self.nets.as_ref().is_none_or(|ids| net.is_some_and(|id| ids.contains(&id)))
            && self.net_classes.as_ref().is_none_or(|ids| ids.iter().any(|id| classes.contains(id)))
            && self.part_groups.as_ref().is_none_or(|ids| ids.iter().any(|id| part_groups.contains(id)))
    }
}

/// Rank of a scoped rule: specificity level, then layer specificity, then authored priority.
/// Rule UUID is never part of rank.
pub(super) type Rank = (Level, (bool, bool), u32);

/// Compute the deterministic precedence rank of one rule without using its UUID.
pub(super) fn rule_rank(rule: &Rule) -> Rank {
    (rule.scope.level(), rule.scope.layer_rank(), rule.priority)
}

/// Validated query context shared by [`Project::resolve_design_rule_for`] and
/// [`Project::explain_design_rules`].
pub(super) struct Context {
    pub(super) board: Uuid,
    pub(super) net: Option<Uuid>,
    pub(super) classes: BTreeSet<Uuid>,
    pub(super) part_instance: Option<crate::part_groups::PartInstanceKey>,
    pub(super) part_groups: BTreeSet<Uuid>,
    pub(super) layer: super::layers::LayerContext,
    pub(super) terms: super::terms::TermContext,
    pub(super) mode: Mode,
}

impl Context {
    pub(super) fn scope_matches(&self, scope: &Scope) -> bool {
        scope.matches(self.board, self.net, &self.classes, &self.part_groups) && self.layer.matches(scope) && self.terms.matches(scope)
    }
}

/// A top-ranked input, without duplicating potentially large scope lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Contributor {
    pub id: Uuid,
    pub revision: u32,
    pub kind: Property,
    pub value_nm: i64,
}

/// One top-ranked rule participating in an explicit conflict or equal-rank tie warning,
/// paired with its [`ContributionStatus`] under the property's [`TiePolicy`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TiedContributor {
    pub id: Uuid,
    pub revision: u32,
    pub kind: Property,
    pub value_nm: i64,
    pub status: ContributionStatus,
}

/// Non-blocking notice emitted when equally ranked hard-limit rules supply different values.
/// The stricter authored bound remains active; both stricter (`active`) and weaker
/// (`less_restrictive`) rules are named in ascending rule UUID order. `effective_value_nm`
/// records the authored tie result (matching `winner`), distinct from any final floor-adjusted
/// `Resolution::value_nm`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TieWarning {
    pub property: Property,
    pub policy: TiePolicy,
    pub effective_value_nm: i64,
    pub message: &'static str,
    pub contributors: Vec<TiedContributor>,
}

/// Electrical-intent owner behind a current-derived minimum track width floor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DerivedFloorSource {
    Net(Uuid),
    NetClasses(Vec<Uuid>),
}

/// Current-derived minimum track width floor when it sets or co-defines the limiting bound in
/// a [`Conflict`], together with its copper layer and electrical-intent owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DerivedFloor {
    pub property: Property,
    pub value_nm: i64,
    pub layer: Uuid,
    pub source: DerivedFloorSource,
}

/// Incompatible dimensions or equally ranked preferences that disagree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Conflict {
    pub properties: Vec<Property>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<TiePolicy>,
    pub message: &'static str,
    pub contributors: Vec<TiedContributor>,
    /// Present when a current-derived minimum width floor sets or co-defines the bound that
    /// triggered this conflict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_floor: Option<DerivedFloor>,
}

/// One requested dimension and the sources of its value, warnings or conflicts.
#[derive(Debug, Default, Serialize)]
pub struct Resolution<'a> {
    pub level: Option<Level>,
    /// Equal-rank combination policy of the requested dimension; absent when no rule matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<TiePolicy>,
    /// Representative of the tightest bound or agreed preference; absent if unresolved.
    pub winner: Option<&'a Rule>,
    /// Shared source of the winning dimension, if it was not authored inline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_set: Option<&'a super::RuleSet>,
    pub contributors: Vec<Contributor>,
    /// Non-blocking warnings when equally ranked hard-limit rules supply different values.
    /// Omitted when empty so single-rule, higher-priority and agreeing-tie replies keep their shape.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<TieWarning>,
    pub conflicts: Vec<Conflict>,
    /// Effective value after current sizing; unknown if requested sizing was inconclusive.
    #[serde(skip)]
    pub value_nm: Option<i64>,
    /// Calculation inputs and provenance, or the reason sizing was inconclusive.
    #[serde(skip)]
    pub derived: Option<Value>,
}

impl Resolution<'_> {
    /// Classify the top-ranked authored contributors of `property` against the authored tie
    /// result without re-resolving or mutating. Mirrors
    /// [`crate::net_classes::Resolution::contribution_statuses`]: bound-defining authored rules
    /// are `Active`, weaker hard-limit rules are `LessRestrictive`, and invalidated preferences
    /// are `Conflicting`. Any current-based width floor is reported separately via `value_nm`,
    /// `derived` and [`Conflict::derived_floor`].
    pub fn contribution_statuses(&self, property: Property) -> impl Iterator<Item = (&Contributor, ContributionStatus)> + '_ {
        let policy = property.tie_policy();
        let effective = if property.is_preference() && self.conflicts.iter().any(|conflict| conflict.properties.contains(&property)) {
            None
        } else {
            policy.combine(self.contributors.iter().filter(|contributor| contributor.kind == property).map(|contributor| contributor.value_nm))
        };
        self.contributors
            .iter()
            .filter(move |contributor| contributor.kind == property)
            .map(move |contributor| (contributor, policy.contribution_status(contributor.value_nm, effective)))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Input<'a> {
    pub(super) rule: &'a Rule,
    pub(super) value_nm: i64,
    pub(super) source: Option<&'a super::RuleSet>,
}

/// Keep the tightest bound, or require agreement for preferences, using the shared per-property
/// [`TiePolicy`]. Rules arrive in ascending UUID order, so the first equivalent representative
/// is stable without letting UUID order decide an engineering outcome.
pub(super) fn combine<'a>(kind: Property, rules: &[Input<'a>]) -> Option<Input<'a>> {
    let effective = kind.tie_policy().combine(rules.iter().map(|input| input.value_nm))?;
    rules.iter().copied().find(|input| input.value_nm == effective)
}

/// Build a non-blocking warning when equally ranked hard-limit rules supply different values.
/// Returns `None` when all values agree (including a single rule) or for preferences.
pub(super) fn hard_tie_warning<'a>(property: Property, rules: impl IntoIterator<Item = (&'a Rule, i64)>, effective: i64) -> Option<TieWarning> {
    let policy = property.tie_policy();
    let message = match policy {
        TiePolicy::StricterMinimum => "Equally ranked rules set different minimums; the strictest minimum applies.",
        TiePolicy::StricterMaximum => "Equally ranked rules set different maximums; the strictest maximum applies.",
        TiePolicy::IntersectAllowedSet | TiePolicy::MustAgree => return None,
    };
    let contributors: Vec<_> = rules
        .into_iter()
        .map(|(rule, value_nm)| TiedContributor {
            id: rule.id,
            revision: rule.revision,
            kind: rule.kind,
            value_nm,
            status: policy.contribution_status(value_nm, Some(effective)),
        })
        .collect();
    if !contributors.iter().any(|contributor| contributor.value_nm != effective) {
        return None;
    }
    Some(TieWarning { property, policy, effective_value_nm: effective, message, contributors })
}

impl Project {
    /// Resolve enabled rules for one object using its current class bindings. Without a net
    /// only board and project scopes match. Rank each kind by level then priority before
    /// combining ties and checking related dimensions. A kind outside [`super::RULE_KINDS`]
    /// returns `InvalidParams`; a supported kind with no matching rule gives an empty result.
    pub fn resolve_design_rule(&self, board: Uuid, net: Option<Uuid>, kind: Property, mode: Mode) -> Result<Resolution<'_>, CommandError> {
        self.resolve_design_rule_on_layer(board, net, kind, mode, None)
    }

    /// Match an optional layer against the addressed board and combine any layer-specific
    /// minimum width floor. Without a layer, skip all layer selectors.
    pub fn resolve_design_rule_on_layer(
        &self,
        board: Uuid,
        net: Option<Uuid>,
        kind: Property,
        mode: Mode,
        layer: Option<Uuid>,
    ) -> Result<Resolution<'_>, CommandError> {
        self.resolve_design_rule_for(board, net, None, layer, None, None, kind, mode)
    }

    /// Validate and resolve shared lookup inputs once for both rule resolution and explanation.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_rule_context(
        &self,
        board: Uuid,
        net: Option<Uuid>,
        part_instance: Option<crate::part_groups::PartInstanceKey>,
        layer: Option<Uuid>,
        object_kind: Option<ObjectKind>,
        at: Option<Point>,
        mode: Mode,
    ) -> Result<Context, CommandError> {
        let terms = super::terms::TermContext::new(object_kind, at)?;
        let view = self.boards().find(|view| view.target.board == board).ok_or_else(|| CommandError::NotFound(format!("Unknown board {board}.")))?;
        let layer = super::layers::LayerContext::new(view.setup(), layer)?;
        let mut classes = BTreeSet::new();
        if let Some(id) = net {
            let record = self.net_registry.canonical_record(id).ok_or_else(|| CommandError::NotFound(format!("Unknown net {id}.")))?;
            if !matches!(record.state, crate::nets::State::Active {}) {
                return Err(CommandError::Unavailable("Design rule resolution needs an active net.".into()));
            }
            classes.extend(record.class_bindings.iter().map(|binding| binding.class));
        }
        let mut part_groups = BTreeSet::new();
        if let Some(key) = part_instance {
            if !self.has_part_instance(key) {
                return Err(CommandError::NotFound(format!("Unknown part instance {}.", crate::part_groups::part_instance_address(key))));
            }
            part_groups.extend(self.groups_of_part_instance(key));
        }
        Ok(Context { board, net, classes, part_instance, part_groups, layer, terms, mode })
    }

    /// Collect the highest-ranked matching enabled rules for every property in one pass over the
    /// project's rule catalog. Shared by resolution and explanation so both paths never diverge.
    pub(super) fn collect_top_groups(&self, context: &Context) -> Result<BTreeMap<Property, Vec<Input<'_>>>, CommandError> {
        let mut groups: BTreeMap<Property, Vec<Input<'_>>> = BTreeMap::new();
        for rule in self.design_rules() {
            if !context.mode.enables(rule.enabled) || !context.scope_matches(&rule.scope) {
                continue;
            }
            let group = groups.entry(rule.kind).or_default();
            if let Some(first) = group.first() {
                match rule_rank(rule).cmp(&rule_rank(first.rule)) {
                    std::cmp::Ordering::Less => continue,
                    std::cmp::Ordering::Greater => group.clear(),
                    std::cmp::Ordering::Equal => {}
                }
            }
            let (value_nm, source) = self.design_rules.dimension(rule)?;
            group.push(Input { rule, value_nm, source: source.map(AsRef::as_ref) });
        }
        Ok(groups)
    }

    /// Match optional net, part-instance, layer, object-kind and board-point filters against the
    /// addressed board. Omitted query terms skip rules that constrain those terms; `part_instance`
    /// reads current part-group memberships at `Level::Class`, while object-kind and region terms
    /// filter matches without changing specificity level or layer rank.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_design_rule_for(
        &self,
        board: Uuid,
        net: Option<Uuid>,
        part_instance: Option<crate::part_groups::PartInstanceKey>,
        layer: Option<Uuid>,
        object_kind: Option<ObjectKind>,
        at: Option<Point>,
        kind: Property,
        mode: Mode,
    ) -> Result<Resolution<'_>, CommandError> {
        super::validate_kind(kind).map_err(CommandError::InvalidParams)?;
        let context = self.build_rule_context(board, net, part_instance, layer, object_kind, at, mode)?;
        let sizing = self.width_sizing_for(&context, Some(kind));
        let groups = self.collect_top_groups(&context)?;
        Ok(resolve_groups(&groups, kind, sizing.as_ref()))
    }

    /// Compute the current-based minimum track width estimate for a validated query context.
    /// Shared by [`Self::resolve_design_rule_for`] and [`Self::explain_design_rules`].
    pub(super) fn width_sizing_for(&self, context: &Context, kind: Option<Property>) -> Option<(Option<DerivedFloor>, Value)> {
        if !matches!(kind, None | Some(Property::MinTrackWidthNm | Property::PreferredTrackWidthNm)) {
            return None;
        }
        let id = context.net?;
        let record = self.net_registry.canonical_record(id)?;
        let setup = self.boards().find(|view| view.target.board == context.board).and_then(|view| view.setup());
        self.width_target_with_source(record, &context.classes, setup, context.layer.layer())
    }

    /// Select one coherent owner's inputs alongside its typed [`DerivedFloorSource`].
    fn width_target_with_source(
        &self,
        record: &crate::nets::Record,
        classes: &BTreeSet<Uuid>,
        setup: Option<&crate::board::setup::BoardSetup>,
        layer: Option<Uuid>,
    ) -> Option<(Option<DerivedFloor>, Value)> {
        let (source, inputs) = if let Some(inputs) = record.authored_intent.width_inputs() {
            let source = DerivedFloorSource::Net(record.id);
            if record.authored_intent.needs_width_review(self, record.id) {
                return Some((None, json!({"source":source,"status":"needs_review"})));
            }
            (source, inputs)
        } else {
            let targets: Vec<_> = classes.iter().filter_map(|id| Some((*id, self.net_classes().get(*id)?.authored_intent.width_inputs()?))).collect();
            let inputs = targets.first()?.1;
            let source = DerivedFloorSource::NetClasses(targets.iter().map(|t| t.0).collect());
            if targets.iter().any(|t| t.1 != inputs) {
                return Some((None, json!({"source":source,"status":"conflicting_classes"})));
            }
            (source, inputs)
        };
        let (Some(current), Some(rise)) = inputs else {
            return Some((None, json!({"source":source,"status":"incomplete_intent","current_a":inputs.0,"rise_k":inputs.1})));
        };
        let Some(layer) = layer else {
            return Some((None, json!({"source":source,"status":"layer_required","current_a":current,"rise_k":rise})));
        };
        let (width, mut report) = crate::board::power::width_estimate(setup, layer, current, rise);
        report["source"] = json!(&source);
        let floor = width.map(|value_nm| DerivedFloor { property: Property::MinTrackWidthNm, value_nm, layer, source });
        Some((floor, report))
    }

    /// Select one coherent owner's inputs. Equal class targets agree; conflicting
    /// targets need an explicit net declaration, not an arbitrary class tie-break. The
    /// current-neck report uses the same selection, so every consumer shares one owner rule.
    pub(crate) fn width_target(
        &self,
        record: &crate::nets::Record,
        classes: &BTreeSet<Uuid>,
        setup: Option<&crate::board::setup::BoardSetup>,
        layer: Option<Uuid>,
    ) -> Option<(Option<i64>, Value)> {
        self.width_target_with_source(record, classes, setup, layer).map(|(floor, report)| (floor.map(|floor| floor.value_nm), report))
    }
}

/// Check the same dimensional relationships as net classes, but only report conflicts
/// involving the requested property. A bad preference cannot invalidate a hard limit.
pub(super) fn resolve_groups<'a>(
    groups: &BTreeMap<Property, Vec<Input<'a>>>,
    kind: Property,
    sizing: Option<&(Option<DerivedFloor>, Value)>,
) -> Resolution<'a> {
    let floor = match kind {
        Property::MinTrackWidthNm | Property::PreferredTrackWidthNm => sizing.and_then(|(floor, _)| floor.as_ref()),
        _ => None,
    };
    let mut result = combine_groups(groups, kind, floor);
    if kind == Property::MinTrackWidthNm
        && let Some((_, report)) = sizing
    {
        let authored = result.value_nm;
        result.value_nm = floor.map(|floor| authored.map_or(floor.value_nm, |a| a.max(floor.value_nm)));
        result.derived = Some(report.clone());
    }
    result
}

/// Combine authored winners, retaining the typed floor only for conflicts it actually defines.
fn combine_groups<'a>(groups: &BTreeMap<Property, Vec<Input<'a>>>, kind: Property, floor: Option<&DerivedFloor>) -> Resolution<'a> {
    let requested = groups.get(&kind).map_or(&[][..], Vec::as_slice);
    if requested.is_empty() && floor.is_none() {
        return Resolution::default();
    }
    let policy = kind.tie_policy();
    let mut winner = combine(kind, requested);
    let mut warnings = Vec::new();
    let mut conflicts = Vec::new();
    let mut sources = BTreeSet::from([kind]);
    let status_rows = |property: Property, effective: Option<i64>| -> Vec<TiedContributor> {
        let prop_policy = property.tie_policy();
        groups
            .get(&property)
            .into_iter()
            .flatten()
            .map(|input| TiedContributor {
                id: input.rule.id,
                revision: input.rule.revision,
                kind: input.rule.kind,
                value_nm: input.value_nm,
                status: prop_policy.contribution_status(input.value_nm, effective),
            })
            .collect()
    };
    if winner.is_none() && !requested.is_empty() {
        conflicts.push(Conflict {
            properties: vec![kind],
            policy: Some(policy),
            message: "Equally ranked preferences disagree; raise one rule's priority to choose.",
            contributors: status_rows(kind, None),
            derived_floor: None,
        });
    } else {
        if let Some(selected) = winner
            && let Some(warning) = hard_tie_warning(kind, requested.iter().map(|input| (input.rule, input.value_nm)), selected.value_nm)
        {
            warnings.push(warning);
        }
        let authored_values: BTreeMap<_, _> =
            groups.iter().filter_map(|(&property, rules)| combine(property, rules).map(|input| (property, input.value_nm))).collect();
        let mut effective_values = authored_values.clone();
        if let Some(derived_floor) = floor {
            effective_values
                .entry(Property::MinTrackWidthNm)
                .and_modify(|min| *min = (*min).max(derived_floor.value_nm))
                .or_insert(derived_floor.value_nm);
        }
        let decisive_floor = floor.filter(|f| authored_values.get(&Property::MinTrackWidthNm).is_none_or(|&a| f.value_nm >= a));
        for (properties, message) in crate::net_classes::relationships(&effective_values) {
            if properties.contains(&kind) {
                if kind.is_preference() || !properties.iter().any(|property| property.is_preference()) {
                    winner = None;
                }
                sources.extend(properties.iter().copied());
                let conflict_contributors = properties
                    .iter()
                    .flat_map(|&property| {
                        let effective = if property.is_preference() { None } else { authored_values.get(&property).copied() };
                        status_rows(property, effective)
                    })
                    .collect();
                let derived_floor = decisive_floor.filter(|_| properties.contains(&Property::MinTrackWidthNm)).cloned();
                conflicts.push(Conflict { properties, policy: None, message, contributors: conflict_contributors, derived_floor });
            }
        }
    }
    let contributors = sources
        .iter()
        .filter_map(|property| groups.get(property))
        .flatten()
        .map(|input| Contributor { id: input.rule.id, revision: input.rule.revision, kind: input.rule.kind, value_nm: input.value_nm })
        .collect();
    Resolution {
        level: requested.first().map(|input| input.rule.scope.level()),
        policy: (!requested.is_empty()).then_some(policy),
        winner: winner.map(|input| input.rule),
        rule_set: winner.and_then(|input| input.source),
        contributors,
        warnings,
        conflicts,
        value_nm: winner.map(|input| input.value_nm),
        derived: None,
    }
}

pub(crate) struct Query {
    pub(super) board: Uuid,
    pub(super) net: Option<Uuid>,
    pub(super) part_instance: Option<crate::part_groups::PartInstanceKey>,
    pub(super) layer: Option<Uuid>,
    pub(super) object_kind: Option<ObjectKind>,
    pub(super) at: Option<Point>,
    pub(super) kind: Property,
    pub(super) mode: Mode,
}

pub(crate) fn parse_query(value: &Value) -> Result<Query, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        board: Uuid,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        net: Option<Uuid>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        part_instance: Option<String>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        layer: Option<Uuid>,
        #[serde(default, deserialize_with = "crate::persistence::present")]
        object_kind: Option<ObjectKind>,
        #[serde(default, deserialize_with = "super::terms::parse_optional_point")]
        at: Option<Point>,
        #[serde(deserialize_with = "super::rule_kind")]
        kind: Property,
        mode: String,
    }
    let Raw { board, net, part_instance, layer, object_kind, at, kind, mode } = super::object(value).map_err(|error| error.to_string())?;
    let part_instance = part_instance
        .map(|address| {
            crate::part_groups::part_instance_key(&address)
                .ok_or_else(|| format!("Expected a part-instance ID such as {}.", crate::part_groups::part_instance_address(1)))
        })
        .transpose()?;
    if let Some(point) = at
        && !crate::wire::valid_point(&point)
    {
        return Err("Query point is out of range.".into());
    }
    let mode = match mode.as_str() {
        "live" => Mode::Live,
        "full" => Mode::Full,
        _ => return Err("Expected live or full.".into()),
    };
    Ok(Query { board, net, part_instance, layer, object_kind, at, kind, mode })
}

pub(crate) fn query_schema() -> Value {
    // Inspection accepts the same rule vocabulary as authoring, not every net-class property.
    let kind = super::draft_schema()["properties"]["kind"].take();
    json!({"type":"object","additionalProperties":false,"required":["board","kind","mode"],"properties":{
        "board":{"type":"string","format":"uuid"},"net":{"type":"string","format":"uuid"},"layer":{"type":"string","format":"uuid"},
        "part_instance":{"type":"string","pattern":"^component-[1-9][0-9]*$"},
        "object_kind":super::terms::object_kind_schema(),
        "at":crate::point_schema(),
        "kind":kind,"mode":{"type":"string","enum":["live","full"]}
    }})
}
