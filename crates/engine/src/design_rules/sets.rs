//! A set owns dimensions, not selectors. A scoped rule or matrix cell borrows one
//! dimension by stable identity, so changing a set never rewrites its consumers.
use super::*;
use crate::net_classes::{Rules, unique_rules, validate_rules};
use std::collections::BTreeMap;

/// A shared, revisioned collection of named dimensions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuleSet {
    pub id: Uuid,
    pub revision: u32,
    pub name: String,
    pub values: Rules,
}

impl<'de> Deserialize<'de> for RuleSet {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: Uuid,
            revision: u32,
            name: String,
            #[serde(deserialize_with = "unique_rules")]
            values: Rules,
        }
        let Raw { id, revision, name, values } = object(deserializer)?;
        Ok(Self { id, revision, name, values })
    }
}

pub(crate) enum Definition {
    Rule(Box<Draft>),
    Set { name: String, values: Rules },
}

fn validate_set(name: &str, values: &Rules) -> Result<(), String> {
    crate::named_catalog::validate_name("rule set", name)?;
    if values.is_empty() {
        return Err("A rule set needs at least one dimension.".into());
    }
    for &kind in values.keys() {
        validate_kind(kind)?;
    }
    validate_rules(values)
}

pub(super) fn parse_set(value: &Value) -> Result<Definition, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        name: String,
        #[serde(deserialize_with = "unique_rules")]
        values: Rules,
    }
    let Raw { name, values } = object(value).map_err(|error| error.to_string())?;
    validate_set(&name, &values)?;
    Ok(Definition::Set { name, values })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub(super) rules: Vec<Arc<Rule>>,
    pub(super) sets: Vec<Arc<RuleSet>>,
}

impl Catalog {
    /// Replace the rule list in an import candidate without discarding its named sets.
    pub(crate) fn replace_rules(&mut self, rules: Vec<Arc<Rule>>) {
        self.rules = rules;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.sets.is_empty()
    }

    /// The oldest record vocabulary that expresses the whole catalog: a part-group term needs
    /// [`PART_GROUP_FORMAT`]; otherwise an object-kind or region term needs [`TERM_FORMAT`];
    /// otherwise a layer or layer-group selector needs [`LAYER_FORMAT`]; otherwise a set, a set
    /// reference or a class-pair cell needs [`SET_FORMAT`]; otherwise the rules decide.
    pub(super) fn format(&self) -> &'static str {
        catalog_format(&self.rules, !self.sets.is_empty())
    }

    pub(super) fn source(&self, rule: &Rule) -> Option<&Arc<RuleSet>> {
        let id = rule.rule_set?;
        let index = self.sets.binary_search_by_key(&id, |set| set.id).ok()?;
        Some(&self.sets[index])
    }

    pub(super) fn dimension(&self, rule: &Rule) -> Result<(i64, Option<&Arc<RuleSet>>), CommandError> {
        let source = self.source(rule);
        let value = rule.value_nm.or_else(|| source?.values.get(&rule.kind).copied());
        value.map(|nm| (nm, source)).ok_or_else(|| CommandError::InvalidParams(format!("Missing dimension for rule {}.", rule.id)))
    }

    pub(super) fn validate_sets(&self) -> Result<(), String> {
        if self.sets.windows(2).any(|pair| pair[0].id >= pair[1].id) {
            return Err("Rule sets must have unique identities in ascending order.".into());
        }
        for set in &self.sets {
            if set.id.is_nil() || set.revision == 0 || self.rules.binary_search_by_key(&set.id, |rule| rule.id).is_ok() {
                return Err("A rule set needs its own non-nil identity and a positive revision.".into());
            }
            validate_set(&set.name, &set.values)?;
        }
        for rule in &self.rules {
            if let Some(id) = rule.rule_set
                && self.source(rule).is_none_or(|set| !set.values.contains_key(&rule.kind))
            {
                return Err(format!("Rule {} needs {} from rule set {id}.", rule.id, rule.kind.as_str()));
            }
        }
        Ok(())
    }

    pub(super) fn insert(&mut self, id: Uuid, revision: u32, draft: Definition) {
        match draft {
            Definition::Rule(draft) => self.rules.push(Arc::new(Rule::from_draft(id, revision, *draft))),
            Definition::Set { name, values } => self.sets.push(Arc::new(RuleSet { id, revision, name, values })),
        }
    }

    pub(super) fn update(&mut self, id: Uuid, draft: Definition) -> Result<bool, CommandError> {
        let missing = || CommandError::NotFound("Unknown identity for this definition type.".into());
        let next = |revision: u32| revision.checked_add(1).ok_or_else(|| CommandError::CapExceeded("Design rule revision exhausted.".into()));
        match draft {
            Definition::Rule(draft) => {
                let rule = self.rules.iter_mut().find(|rule| rule.id == id).ok_or_else(missing)?;
                if rule.draft() == *draft {
                    return Ok(false);
                }
                *rule = Arc::new(Rule::from_draft(id, next(rule.revision)?, *draft));
            }
            Definition::Set { name, values } => {
                let set = self.sets.iter_mut().find(|set| set.id == id).ok_or_else(missing)?;
                if set.name == name && set.values == values {
                    return Ok(false);
                }
                *set = Arc::new(RuleSet { id, revision: next(set.revision)?, name, values });
            }
        }
        Ok(true)
    }
}

/// A selected matrix rule and its effective clearance, including both source revisions
/// and any non-blocking warning when equally ranked cells supplied different clearances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Cell {
    pub rule: Arc<Rule>,
    pub value_nm: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_set: Option<Arc<RuleSet>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<super::TieWarning>,
}

impl Project {
    /// Named dimensions in ascending set identity order.
    pub fn rule_sets(&self) -> &[Arc<RuleSet>] {
        &self.design_rules.sets
    }

    /// Choose once per unordered pair, even if both objects belong to both classes.
    /// Board selectors outrank project cells, then priority wins; equal-priority ties tighten to
    /// the largest clearance under [`Property::ClearanceNm`]'s [`TiePolicy`], emit a non-blocking
    /// [`TieWarning`] when values differ, and use lowest rule identity only to stabilize display
    /// order among equal clearances.
    pub(crate) fn matrix_cells(&self, left: &[Uuid], right: &[Uuid], board: Option<Uuid>) -> Result<Vec<Cell>, CommandError> {
        #[derive(Clone, Copy)]
        struct Candidate<'a> {
            rule: &'a Arc<Rule>,
            value_nm: i64,
            source: Option<&'a Arc<RuleSet>>,
        }
        let mut groups: BTreeMap<[Uuid; 2], Vec<Candidate<'_>>> = BTreeMap::new();
        let rank = |rule: &Rule| (rule.scope.boards.is_some(), rule.priority);
        for rule in self.design_rules() {
            let Some(pair @ [a, b]) = rule.scope.class_pair else { continue };
            if rule.scope.boards.as_ref().is_some_and(|ids| board.is_none_or(|id| !ids.contains(&id))) {
                continue;
            }
            if (left.contains(&a) && right.contains(&b)) || (left.contains(&b) && right.contains(&a)) {
                let group = groups.entry(pair).or_default();
                if let Some(first) = group.first() {
                    match rank(rule).cmp(&rank(first.rule)) {
                        std::cmp::Ordering::Less => continue,
                        std::cmp::Ordering::Greater => group.clear(),
                        std::cmp::Ordering::Equal => {}
                    }
                }
                let (value_nm, source) = self.design_rules.dimension(rule)?;
                group.push(Candidate { rule, value_nm, source });
            }
        }
        let policy = Property::ClearanceNm.tie_policy();
        Ok(groups
            .into_values()
            .filter_map(|group| {
                let effective = policy.combine(group.iter().map(|candidate| candidate.value_nm))?;
                let selected = group.iter().copied().find(|candidate| candidate.value_nm == effective)?;
                let warning = super::resolve::hard_tie_warning(
                    Property::ClearanceNm,
                    group.iter().map(|candidate| (candidate.rule.as_ref(), candidate.value_nm)),
                    effective,
                );
                Some(Cell { rule: Arc::clone(selected.rule), value_nm: selected.value_nm, rule_set: selected.source.cloned(), warning })
            })
            .collect())
    }
}
