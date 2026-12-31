//! Schematic declarations, not effective board rules. Targets are persistent net identities in
//! the owning project. A retired identity remains readable, never followed by name or successor.

use crate::{CommandError, Project, Session, design_rules, net_classes::Property, nets::State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// Replace all schematic requests in the inspected project.
pub const SET: &str = "schematic.set_directives";

/// Maximum number of declarations in a project.
pub const MAX_DIRECTIVES: usize = 1024;
/// Maximum number of entries sharing a source net and directive identity.
pub const MAX_ENTRIES: usize = 16;

/// One authored requirement. A pair's positive member is the directive's target net.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    /// Dimensional rule using the same units and value limits as a project design rule.
    Rule {
        #[serde(deserialize_with = "design_rules::rule_kind")]
        property: Property,
        value_nm: i64,
        priority: u32,
    },
    /// Requested membership in an existing project net class.
    Class { class: Uuid },
    /// Requested differential relationship and edge-to-edge separation, not a created pair.
    Pair { negative: Uuid, name: String, gap_nm: i64 },
    /// Target only; calculation still needs a stackup, reference and geometry.
    Impedance { target_milliohms: u32 },
    /// Required reference conductor, not evidence of connected or filled copper.
    Reference { net: Uuid },
}

/// Stable project-local identity, schematic target and ordered authored intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Directive {
    pub id: Uuid,
    pub net: Uuid,
    pub entries: Vec<Entry>,
    /// An authored target split or merged since review, even if its UUID survived.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub topology_changed: bool,
}

impl<'de> Deserialize<'de> for Directive {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct NamedEntry(#[serde(deserialize_with = "design_rules::object")] Entry);
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            id: Uuid,
            net: Uuid,
            entries: Vec<NamedEntry>,
            #[serde(default)]
            topology_changed: bool,
        }
        let Raw { id, net, entries, topology_changed } = design_rules::object(deserializer)?;
        Ok(Self { id, net, entries: entries.into_iter().map(|entry| entry.0).collect(), topology_changed })
    }
}

impl Directive {
    /// Yield every persistent net UUID referenced by this directive: the subject net followed by
    /// any differential-pair negative net and reference net.
    pub(crate) fn targets(&self) -> impl Iterator<Item = Uuid> + '_ {
        std::iter::once(self.net).chain(self.entries.iter().filter_map(|entry| match entry {
            Entry::Pair { negative, .. } => Some(*negative),
            Entry::Reference { net } => Some(*net),
            _ => None,
        }))
    }

    /// Inactive targets need explicit reconciliation. Even a live target does not imply that
    /// the requirement has been applied or electrically verified.
    pub fn has_inactive_target(&self, project: &Project) -> bool {
        self.targets().any(|net| !project.net_registry.canonical_record(net).is_some_and(|r| matches!(r.state, State::Active {})))
    }

    /// Existing relationships remain authoritative. A request can precede assignment, but
    /// cannot silently override different membership, polarity, name or pending pair review.
    /// Bindings and pairs created by schematic directives and still unmodified on the board are
    /// reconciled by the next complete Update PCB rather than treated as external conflicts.
    pub fn needs_review(&self, project: &Project) -> bool {
        if self.topology_changed || self.has_inactive_target(project) {
            return true;
        }
        let applied = project.board.applied_directives.as_ref();
        self.entries.iter().any(|entry| match entry {
            Entry::Class { class } => project.net_registry.canonical_record(self.net).is_some_and(|record| {
                !record.class_bindings.iter().any(|binding| binding.class == *class)
                    && record.class_bindings.iter().any(|binding| !applied.owns_class_binding(self.net, binding))
            }),
            Entry::Pair { negative, name, .. } => project.differential_pairs().iter().any(|pair| {
                let members = [pair.positive, pair.negative];
                (members.contains(&self.net) || members.contains(negative))
                    && !applied.pair_reconcilable_for(project, self.id, self.net, *negative, pair)
                    && (pair.positive != self.net
                        || pair.negative != *negative
                        || pair.name != *name
                        || !matches!(pair.state, crate::nets::PairState::Active {}))
            }),
            Entry::Reference { .. } | Entry::Rule { .. } | Entry::Impedance { .. } => false,
        })
    }

    /// Validate directive identity, entry count, per-entry ranges and uniqueness, and that every
    /// referenced net and class exists in `project`. Existing inactive nets remain valid so
    /// historical declarations stay readable until reviewed.
    fn validate(&self, project: &Project) -> Result<(), String> {
        if self.id.is_nil() || self.entries.is_empty() || self.entries.len() > MAX_ENTRIES {
            return Err(format!("A schematic directive requires a non-nil UUID and 1 to {MAX_ENTRIES} entries."));
        }
        if let Some(net) = self.targets().find(|net| project.net_registry.canonical_record(*net).is_none()) {
            return Err(format!("Directive {} names unknown net {net}.", self.id));
        }
        let mut properties = BTreeSet::new();
        let mut classes = BTreeSet::new();
        let mut pair = None;
        let mut reference = None;
        let mut impedance = None;
        for entry in &self.entries {
            match entry {
                Entry::Rule { property, value_nm, .. } => {
                    design_rules::validate_value(*property, *value_nm)?;
                    if !properties.insert(property) {
                        return Err(format!("Repeated {} in directive {}.", property.as_str(), self.id));
                    }
                }
                Entry::Class { class } => {
                    if !classes.insert(class) || project.net_classes().get(*class).is_none() {
                        return Err(format!("Repeated or unknown class {class} in directive {}.", self.id));
                    }
                }
                Entry::Pair { name, negative, gap_nm } => {
                    crate::named_catalog::validate_name("pair", name)?;
                    if pair.replace(*negative).is_some() || *negative == self.net || !(1..=Property::ClearanceNm.range().1).contains(gap_nm) {
                        return Err(format!("Invalid pair members, gap or repeated pair in directive {}.", self.id));
                    }
                }
                Entry::Impedance { target_milliohms } => {
                    if *target_milliohms == 0 || impedance.replace(*target_milliohms).is_some() {
                        return Err(format!("Repeated or zero impedance target in directive {}.", self.id));
                    }
                }
                Entry::Reference { net } => {
                    if reference.replace(*net).is_some() || *net == self.net {
                        return Err(format!("Repeated or self reference in directive {}.", self.id));
                    }
                }
            }
        }
        if pair.is_some() && pair == reference {
            return Err(format!("Directive {} uses a pair member as its reference.", self.id));
        }
        Ok(())
    }
}

/// Validate a project's schematic directives: at most [`MAX_DIRECTIVES`] records in strictly
/// increasing UUID order, each valid against `project`.
pub(crate) fn validate(project: &Project, directives: &[Directive]) -> Result<(), String> {
    if directives.len() > MAX_DIRECTIVES || directives.windows(2).any(|d| d[0].id >= d[1].id) {
        return Err(format!("List at most {MAX_DIRECTIVES} schematic directives in strictly increasing UUID order."));
    }
    for directive in directives {
        directive.validate(project)?;
    }
    Ok(())
}

/// Whether any directive holds an impedance target, which selects a newer project format.
pub(crate) fn has_impedance(directives: &[Directive]) -> bool {
    directives.iter().flat_map(|directive| &directive.entries).any(|entry| matches!(entry, Entry::Impedance { .. }))
}

/// Board targets retain only requirements without a standalone dimensional rule or membership.
pub(crate) fn validate_targets(project: &Project, targets: &[Directive]) -> Result<(), String> {
    if targets.iter().flat_map(|d| &d.entries).any(|entry| matches!(entry, Entry::Rule { .. } | Entry::Class { .. })) {
        return Err("Unexpected rule or class in board electrical targets.".into());
    }
    validate(project, targets)
}

/// One board-and-net scoped design rule created and managed by a schematic directive.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct AppliedRule {
    pub directive: Uuid,
    pub property: Property,
    pub rule: Uuid,
    pub net: Uuid,
    pub value_nm: i64,
    pub priority: u32,
    pub revision: u32,
}

impl<'de> Deserialize<'de> for AppliedRule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            directive: Uuid,
            #[serde(deserialize_with = "design_rules::rule_kind")]
            property: Property,
            rule: Uuid,
            net: Uuid,
            value_nm: i64,
            priority: u32,
            revision: u32,
        }
        let Raw { directive, property, rule, net, value_nm, priority, revision } = design_rules::object(deserializer)?;
        Ok(Self { directive, property, rule, net, value_nm, priority, revision })
    }
}

impl AppliedRule {
    /// Deterministic rule name written by directive board update.
    pub(crate) fn generated_name(directive: Uuid, property: Property) -> String {
        format!("Schematic {directive} {}", property.as_str())
    }

    /// True only while the board rule still matches the exact name, fields and revision last
    /// written by Update PCB, so manual edits or reimports are never silently overwritten or deleted.
    pub(crate) fn matches_rule(&self, rule: &design_rules::Rule, board: Uuid) -> bool {
        rule.id == self.rule
            && rule.revision == self.revision
            && rule.name == Self::generated_name(self.directive, self.property)
            && rule.kind == self.property
            && rule.value_nm == self.value_nm
            && rule.priority == self.priority
            && rule.enabled == design_rules::Enabled { live: true, full: true }
            && rule.scope == design_rules::Scope { boards: Some(vec![board]), nets: Some(vec![self.net]), net_classes: None }
    }
}

/// One net-class membership created and managed by a schematic directive on this board.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct AppliedClass {
    pub directive: Uuid,
    pub net: Uuid,
    pub class: Uuid,
    /// True when the user manually removed or replaced `(class, origin: net)` on `net` itself
    /// while another active net still carries an inherited `(class, origin: net)` copy from a
    /// split/merge. Only copies still owned by the directive may be cleaned up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub origin_detached: bool,
    /// Active successors that inherited a manual replacement with the same origin and class.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub detached_descendants: BTreeSet<Uuid>,
}

impl<'de> Deserialize<'de> for AppliedClass {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            directive: Uuid,
            net: Uuid,
            class: Uuid,
            #[serde(default)]
            origin_detached: bool,
            #[serde(default)]
            detached_descendants: BTreeSet<Uuid>,
        }
        let Raw { directive, net, class, origin_detached, detached_descendants } = design_rules::object(deserializer)?;
        Ok(Self { directive, net, class, origin_detached, detached_descendants })
    }
}

/// One differential pair created and managed by a schematic directive on this board.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct AppliedPair {
    pub directive: Uuid,
    pub pair: Uuid,
    pub positive: Uuid,
    pub negative: Uuid,
    pub name: String,
}

impl<'de> Deserialize<'de> for AppliedPair {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            directive: Uuid,
            pair: Uuid,
            positive: Uuid,
            negative: Uuid,
            name: String,
        }
        let Raw { directive, pair, positive, negative, name } = design_rules::object(deserializer)?;
        Ok(Self { directive, pair, positive, negative, name })
    }
}

impl AppliedPair {
    /// True while the registry pair still has the exact identity, members and name last written
    /// by Update PCB (independent of whether topology reconciliation later marked it NeedsReview).
    pub(crate) fn matches_pair_fields(&self, pair: &crate::nets::Pair) -> bool {
        pair.id == self.pair && pair.positive == self.positive && pair.negative == self.negative && pair.name == self.name
    }

    /// True only while the registry pair still matches the exact active record last written by
    /// Update PCB, so manual edits or unreviewed `NeedsReview` states are never silently overwritten.
    pub(crate) fn matches_pair(&self, pair: &crate::nets::Pair) -> bool {
        self.matches_pair_fields(pair) && matches!(pair.state, crate::nets::PairState::Active {})
    }
}

/// Board-owned record of rules, class memberships and differential pairs created by reviewed
/// Update PCB transfers, enabling directive edits and deletions to propagate without touching
/// manually authored board rules, memberships or pairs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AppliedDirectives {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AppliedRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<AppliedClass>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<AppliedPair>,
}

fn non_empty_list<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Vec<T>, D::Error> {
    let items = Vec::<T>::deserialize(deserializer)?;
    if items.is_empty() {
        return Err(serde::de::Error::custom("Applied directive lists must be omitted when empty."));
    }
    Ok(items)
}

impl<'de> Deserialize<'de> for AppliedDirectives {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default, deserialize_with = "non_empty_list")]
            rules: Vec<AppliedRule>,
            #[serde(default, deserialize_with = "non_empty_list")]
            classes: Vec<AppliedClass>,
            #[serde(default, deserialize_with = "non_empty_list")]
            pairs: Vec<AppliedPair>,
        }
        let Raw { rules, classes, pairs } = design_rules::object(deserializer)?;
        Ok(Self { rules, classes, pairs })
    }
}

impl AppliedDirectives {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.classes.is_empty() && self.pairs.is_empty()
    }

    /// Persistent net identities referenced by any managed directive artifact on this board.
    pub(crate) fn nets(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.rules.iter().map(|r| r.net).chain(self.classes.iter().map(|c| c.net)).chain(self.pairs.iter().flat_map(|p| [p.positive, p.negative]))
    }

    /// True if `binding` on `net` is owned by an applied directive (directly on its origin net,
    /// unless detached on that origin, or inherited from that origin across a split/merge).
    pub(crate) fn owns_class_binding(&self, net: Uuid, binding: &crate::nets::ClassBinding) -> bool {
        self.classes.iter().any(|c| {
            c.net == binding.origin && c.class == binding.class && !(c.origin_detached && net == c.net) && !c.detached_descendants.contains(&net)
        })
    }

    /// Follow manual copies along the same edges used to inherit class bindings. A merge
    /// deduplicates identical bindings, so any manual contributor protects the result.
    pub(crate) fn inherit_detachments(
        board: &mut Arc<crate::board::Board>,
        before: &Project,
        after: &std::collections::BTreeMap<Uuid, crate::nets::Record>,
        continuations: &std::collections::BTreeMap<Uuid, Vec<Uuid>>,
    ) {
        let classes = &board.applied_directives.classes;
        if !classes.iter().any(|c| c.origin_detached || !c.detached_descendants.is_empty()) {
            return;
        }
        let mut next = classes.clone();
        for item in &mut next {
            let mut detached = BTreeSet::new();
            for source in item.detached_descendants.iter().copied().chain(item.origin_detached.then_some(item.net)) {
                let Some(record) = before.net_registry.canonical_record(source) else { continue };
                if matches!(record.state, State::Active {}) && record.class_bindings.iter().any(|b| b.origin == item.net && b.class == item.class) {
                    if let Some(branches) = continuations.get(&source) {
                        detached.extend(branches.iter().copied());
                    } else {
                        detached.insert(source);
                    }
                }
            }
            if detached.remove(&item.net) {
                item.origin_detached = true;
            } else if item.origin_detached
                && after.get(&item.net).is_some_and(|record| {
                    matches!(record.state, State::Active {})
                        && record.class_bindings.binary_search(&crate::nets::ClassBinding { origin: item.net, class: item.class }).is_ok()
                })
            {
                // Continuing the net alone does not restore a removed assignment. With no
                // manual contributor above, a matching inherited copy is directive-owned.
                item.origin_detached = false;
            }
            item.detached_descendants = detached;
        }
        if next != *classes {
            Arc::make_mut(&mut Arc::make_mut(board).applied_directives).classes = next;
        }
    }

    /// Revoke board ownership of `(net, class)` on `net` itself when a manual edit removes or
    /// replaces that binding. If another active net still carries an inherited `(class, origin: net)`
    /// copy from a split/merge, retain the entry with `origin_detached = true` so the next
    /// complete Update PCB can clean up those inherited copies without touching `net`.
    /// Also prune any `origin_detached` entries that no active non-origin net still carries.
    pub(crate) fn revoke_class_on_net(board: &mut Arc<crate::board::Board>, records: &[crate::nets::Record], revoked: &BTreeSet<(Uuid, Uuid)>) {
        if board.applied_directives.classes.is_empty() {
            return;
        }
        let has_other_active_descendant = |applied: &AppliedClass| {
            records.iter().any(|record| {
                record.id != applied.net
                    && !applied.detached_descendants.contains(&record.id)
                    && matches!(record.state, State::Active {})
                    && record.class_bindings.iter().any(|binding| binding.class == applied.class && binding.origin == applied.net)
            })
        };
        let mut next = board.applied_directives.classes.clone();
        let mut changed = false;
        next.retain_mut(|applied| {
            if revoked.contains(&(applied.net, applied.class)) {
                if has_other_active_descendant(applied) {
                    if !applied.origin_detached {
                        applied.origin_detached = true;
                        changed = true;
                    }
                    true
                } else {
                    changed = true;
                    false
                }
            } else if applied.origin_detached && !has_other_active_descendant(applied) {
                changed = true;
                false
            } else {
                true
            }
        });
        if changed {
            Arc::make_mut(&mut Arc::make_mut(board).applied_directives).classes = next;
        }
    }

    /// Detach directive ownership of `rule` when a manual rule command removes, updates or
    /// creates that rule UUID. Leaves `board` shared and untouched when not managed.
    pub(crate) fn revoke_rule(board: &mut Arc<crate::board::Board>, rule: Uuid) {
        if board.applied_directives.rules.iter().any(|applied| applied.rule == rule) {
            Arc::make_mut(&mut Arc::make_mut(board).applied_directives).rules.retain(|applied| applied.rule != rule);
        }
    }

    /// Detach directive ownership of every rule in `rules` when a rule-set import removes,
    /// modifies or inserts rules under those UUIDs. Leaves `board` shared when unaffected.
    pub(crate) fn revoke_rules(board: &mut Arc<crate::board::Board>, rules: &BTreeSet<Uuid>) {
        if !rules.is_empty() && board.applied_directives.rules.iter().any(|applied| rules.contains(&applied.rule)) {
            Arc::make_mut(&mut Arc::make_mut(board).applied_directives).rules.retain(|applied| !rules.contains(&applied.rule));
        }
    }

    /// Detach directive ownership of `pair` when a manual pair command removes, updates or
    /// creates that pair UUID. Leaves `board` shared and untouched when not managed.
    pub(crate) fn revoke_pair(board: &mut Arc<crate::board::Board>, pair: Uuid) {
        if board.applied_directives.pairs.iter().any(|applied| applied.pair == pair) {
            Arc::make_mut(&mut Arc::make_mut(board).applied_directives).pairs.retain(|applied| applied.pair != pair);
        }
    }

    /// A complete update releases managed pairs before staging their replacements. Check the
    /// owner's final endpoints, not the transient occupancy before coordinated edits.
    pub(crate) fn pair_reconcilable_for(&self, project: &Project, directive: Uuid, positive: Uuid, negative: Uuid, pair: &crate::nets::Pair) -> bool {
        self.pairs.iter().any(|applied| {
            if !applied.matches_pair_fields(pair) {
                return false;
            }
            if applied.directive == directive {
                return matches!(pair.state, crate::nets::PairState::Active {}) || applied.positive != positive || applied.negative != negative;
            }
            let directives = project.schematic_directives();
            let Ok(index) = directives.binary_search_by_key(&applied.directive, |d| d.id) else {
                return true; // Deleted owner.
            };
            let owner = &directives[index];
            let requested = [positive, negative];
            !owner.entries.iter().any(|entry| match entry {
                Entry::Pair { negative, .. } => {
                    owner.topology_changed || owner.has_inactive_target(project) || requested.contains(&owner.net) || requested.contains(negative)
                }
                _ => false,
            })
        })
    }

    /// Validate canonical ordering, bounds, field ranges, net registry references and matching
    /// board rule/pair targets.
    pub(crate) fn validate(&self, project: &Project) -> Result<(), String> {
        if self.rules.len() > design_rules::MAX_RULES
            || self.classes.len() > MAX_DIRECTIVES * MAX_ENTRIES
            || self.pairs.len() > crate::nets::MAX_PAIRS
        {
            return Err("Applied directive record exceeds capacity.".into());
        }
        let board = project.board_target().map(|target| target.board);
        let mut rule_ids = BTreeSet::new();
        for (index, item) in self.rules.iter().enumerate() {
            let (min, max) = item.property.range();
            let matches_target = board.is_some_and(|board| {
                project
                    .design_rules()
                    .binary_search_by_key(&item.rule, |rule| rule.id)
                    .ok()
                    .is_some_and(|pos| item.matches_rule(&project.design_rules()[pos], board))
            });
            if item.directive.is_nil()
                || item.rule.is_nil()
                || item.net.is_nil()
                || item.revision == 0
                || !(min..=max).contains(&item.value_nm)
                || !rule_ids.insert(item.rule)
                || project.net_registry.canonical_record(item.net).is_none()
                || !matches_target
            {
                return Err("Invalid applied directive rule record.".into());
            }
            if index > 0 && (self.rules[index - 1].directive, self.rules[index - 1].property) >= (item.directive, item.property) {
                return Err("Applied directive rules must be strictly ordered by directive and property.".into());
            }
        }
        for (index, item) in self.classes.iter().enumerate() {
            if item.directive.is_nil()
                || item.net.is_nil()
                || item.class.is_nil()
                || project.net_registry.canonical_record(item.net).is_none()
                || item.detached_descendants.iter().any(|&id| id == item.net || project.net_registry.canonical_record(id).is_none())
            {
                return Err("Invalid applied directive class record.".into());
            }
            if index > 0
                && (self.classes[index - 1].directive, self.classes[index - 1].net, self.classes[index - 1].class)
                    >= (item.directive, item.net, item.class)
            {
                return Err("Applied directive classes must be strictly ordered without duplicates.".into());
            }
        }
        let mut pair_ids = BTreeSet::new();
        for (index, item) in self.pairs.iter().enumerate() {
            crate::named_catalog::validate_name("pair", &item.name)?;
            let matches_target = project
                .differential_pairs()
                .binary_search_by_key(&item.pair, |pair| pair.id)
                .ok()
                .is_some_and(|pos| item.matches_pair_fields(&project.differential_pairs()[pos]));
            if item.directive.is_nil()
                || item.pair.is_nil()
                || item.positive.is_nil()
                || item.negative.is_nil()
                || item.positive == item.negative
                || !pair_ids.insert(item.pair)
                || project.net_registry.canonical_record(item.positive).is_none()
                || project.net_registry.canonical_record(item.negative).is_none()
                || !matches_target
            {
                return Err("Invalid applied directive pair record.".into());
            }
            if index > 0 && self.pairs[index - 1].directive >= item.directive {
                return Err("Applied directive pairs must be strictly ordered by directive.".into());
            }
        }
        Ok(())
    }
}

impl Project {
    /// Authored schematic intent, independent of board update or electrical qualification.
    pub fn schematic_directives(&self) -> &[Directive] {
        &self.schematic_directives
    }
}

/// Authoring schema shares the design-rule ranges and the native record's closed variants.
pub(crate) fn schema() -> Value {
    let id = crate::non_nil_uuid_schema();
    let (property, dimension, ranges) = design_rules::dimension_schema("property");
    let rule = json!({"type":"object","additionalProperties":false,"required":["kind","property","value_nm","priority"],
        "properties":{"kind":{"const":"rule"},"property":property,"value_nm":dimension,"priority":{"type":"integer","minimum":0,"maximum":u32::MAX}},
        "allOf":ranges});
    json!({"type":"array","maxItems":MAX_DIRECTIVES,"items":{
        "type":"object","additionalProperties":false,"required":["id","net","entries"],
        "properties":{"id":id,"net":id,"topology_changed":{"type":"boolean"},
        "entries":{"type":"array","minItems":1,"maxItems":MAX_ENTRIES,"items":{"oneOf":[rule,
            {"type":"object","additionalProperties":false,"required":["kind","class"],"properties":{"kind":{"const":"class"},"class":id}},
            {"type":"object","additionalProperties":false,"required":["kind","negative","name","gap_nm"],"properties":{
                "kind":{"const":"pair"},"negative":id,"name":{"type":"string","minLength":1,"maxLength":crate::nets::MAX_PAIR_NAME_CHARS},
                "gap_nm":{"type":"integer","minimum":1,"maximum":Property::ClearanceNm.range().1}}},
            {"type":"object","additionalProperties":false,"required":["kind","net"],"properties":{"kind":{"const":"reference"},"net":id}},
            {"type":"object","additionalProperties":false,"required":["kind","target_milliohms"],"properties":{
                "kind":{"const":"impedance"},"target_milliohms":{"type":"integer","minimum":1,"maximum":u32::MAX}}}
        ]}}}
    }})
}

impl Session {
    /// Decode the command through the same record codec used for reopening projects.
    pub(crate) fn edit_directives(&mut self, params: &Value) -> Result<(), CommandError> {
        self.check_revision(params)?;
        let project = serde_json::from_value(params["project"].clone()).map_err(|e| CommandError::InvalidParams(e.to_string()))?;
        let list = serde_json::from_value(params["directives"].clone()).map_err(|e| CommandError::InvalidParams(e.to_string()))?;
        self.set_schematic_directives(project, self.revision(), list)
    }

    /// Replace the project's schematic declarations in one undo step. Keep unchanged historical
    /// declarations during other edits, but don't author new intent against inactive nets.
    ///
    /// # Errors
    /// Reject stale project snapshots, invalid records and unresolved new targets.
    pub fn set_schematic_directives(&mut self, project_id: Uuid, expected_revision: u64, mut directives: Vec<Directive>) -> Result<(), CommandError> {
        if self.scope() == crate::SessionScope::ReadOnly {
            return Err(CommandError::OutOfScope { command: SET });
        }
        let project = self.open_project()?;
        if project.id() != project_id || self.revision() != expected_revision {
            return Err(CommandError::StaleRevision { current: self.revision() });
        }
        directives.sort_by_key(|d| d.id);
        validate(project, &directives).map_err(CommandError::InvalidParams)?;
        let old = project.schematic_directives();
        if old == directives {
            return Ok(());
        }
        for directive in &directives {
            if directive.has_inactive_target(project) && !old.binary_search_by_key(&directive.id, |d| d.id).is_ok_and(|i| old[i] == *directive) {
                return Err(CommandError::InvalidParams(format!("Directive {} requires active net targets.", directive.id)));
            }
        }
        let mut candidate = project.clone();
        candidate.prepare_storage_metadata().map_err(CommandError::InvalidParams)?;
        candidate.schematic_directives = Arc::new(directives);
        let prepared = self.prepare_change(candidate)?;
        self.publish(prepared);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
