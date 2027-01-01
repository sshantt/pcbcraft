//! Resolve requests against proposed terminal membership, never display names. Only the
//! complete board proposal can accept directives; narrower ECOs leave them for another review.
use super::Baseline;
use crate::{
    CommandError, Project,
    board::matching_groups::Member,
    design_rules::{self, Enabled, Mode, RULE_KINDS, Rule, Scope},
    directives::{AppliedClass, AppliedDirectives, AppliedPair, AppliedRule, Directive, Entry},
    net_classes::Property,
    nets::{ClassBinding, Pair},
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

type AppliedRuleMap = BTreeMap<(Uuid, Property), AppliedRule>;
type DesiredRuleMap = BTreeMap<(Uuid, Property), (Uuid, i64, u32)>;
type AppliedPairMap = BTreeMap<Uuid, AppliedPair>;

#[derive(Clone, Copy)]
struct RuleRequest {
    directive: Uuid,
    net: Uuid,
    kind: Property,
    value_nm: i64,
    priority: u32,
}

/// Derive a repeatable UUID v8 from a fixed domain and stable inputs so two copies accepting
/// the same directive produce the same rule or pair identity.
fn derived_uuid(domain: &[u8], update: impl FnOnce(&mut Sha256)) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(domain);
    update(&mut hash);
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Reserve the same historical pair members as `matching_groups::references_pair` once per
/// proposal. Include original pairs even while they are detached for an in-place edit.
fn reserved_pair_ids(project: &Project) -> BTreeSet<Uuid> {
    let mut ids: BTreeSet<_> = project.net_registry.records.iter().map(|record| record.id).collect();
    ids.extend(project.differential_pairs().iter().map(|pair| pair.id));
    for member in project.matching_groups().iter().flat_map(|group| &group.members) {
        if let Member::Pair { pair } = member {
            ids.insert(*pair);
        }
    }
    ids
}

/// Native and command views share the same messages and exact candidate identities.
#[derive(Debug, Default, Serialize)]
pub struct DirectiveReview {
    pub messages: Vec<String>,
    pub conflicts: Vec<String>,
    pub changed: bool,
    pub deferred: bool,
}

impl DirectiveReview {
    /// Build only detached state. The caller discards the entire draft on any conflict.
    pub(super) fn stage(&mut self, project: &Project, proposed: &Baseline, next: &mut Project) -> Result<(), CommandError> {
        let terminals = project.persistent_terminal_nets()?;
        let mut mapping = BTreeMap::new();
        for (index, net) in proposed.nets.iter().enumerate() {
            for pin in &net.terminals {
                if let Some(id) = terminals.get(&(pin.component, pin.terminal.clone())) {
                    mapping.insert(*id, index);
                }
            }
        }

        // First validate all current schematic directives against proposed terminals and review gates.
        let mut ready = Vec::new();
        for directive in project.schematic_directives() {
            let id = directive.id;
            for net in directive.targets() {
                if let Some(index) = mapping.get(&net) {
                    let label = proposed.resolved_net_name(*index).unwrap_or_else(|| format!("connection {}", index + 1));
                    self.messages.push(format!("Directive {id}: {net} → {label} (board net {}).", index + 1));
                } else {
                    self.conflicts.push(format!("Directive {id}: no proposed board terminals for net {net}."));
                }
            }
            if directive.needs_review(project) {
                self.conflicts.push(format!("Directive {id}: reconcile topology, inactive targets, existing class or pair membership before Apply."));
                continue;
            }
            ready.push(directive);
        }

        // Collect desired artifacts from ready directives so Phase 1 can release retired or edited
        // directive-owned artifacts before Phase 2 stages updated/new ones.
        let mut desired_rules: BTreeMap<(Uuid, Property), (Uuid, i64, u32)> = BTreeMap::new();
        let mut desired_classes: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
        let mut desired_pairs: BTreeMap<Uuid, (Uuid, Uuid, &str)> = BTreeMap::new();
        for directive in &ready {
            for entry in &directive.entries {
                match entry {
                    Entry::Rule { property, value_nm, priority } => {
                        desired_rules.insert((directive.id, *property), (directive.net, *value_nm, *priority));
                    }
                    Entry::Class { class } => {
                        desired_classes.insert((directive.net, *class));
                    }
                    Entry::Pair { negative, name, .. } => {
                        desired_pairs.insert(directive.id, (directive.net, *negative, name.as_str()));
                    }
                    Entry::Reference { .. } | Entry::Impedance { .. } => {}
                }
            }
        }

        let prior = project.board.applied_directives.as_ref();
        let mut affected_nets = BTreeSet::new();
        let mut class_nets = BTreeSet::new();
        let (kept_rules, mut reusable_rules) = self.release_rules(next, proposed.board, prior, &desired_rules, &mut affected_nets);
        let prior_owned_classes = self.release_classes(next, prior, &desired_classes, &mut class_nets);
        let (kept_pairs, mut reusable_pairs) = self.release_pairs(next, prior, &desired_pairs);
        let mut reserved_ids = BTreeSet::new();
        if desired_pairs.keys().any(|id| !kept_pairs.contains_key(id) && !reusable_pairs.contains_key(id)) {
            reserved_ids = reserved_pair_ids(project);
        }

        let mut next_applied = AppliedDirectives::default();
        let mut newly_created_classes: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
        let mut targets = Vec::new();
        let mut requested = BTreeMap::new();
        let mut rules = BTreeMap::<_, Vec<RuleRequest>>::new();

        for directive in &ready {
            let mut electrical = (*directive).clone();
            electrical.entries.clear();
            for entry in &directive.entries {
                match entry {
                    Entry::Rule { .. } => {} // Staged below after class membership is final.
                    Entry::Class { class } => {
                        self.membership(
                            next,
                            directive.id,
                            directive.net,
                            *class,
                            &prior_owned_classes,
                            &mut newly_created_classes,
                            &mut next_applied.classes,
                        );
                        class_nets.insert(directive.net);
                    }
                    Entry::Pair { negative, name, gap_nm } => {
                        self.pair(
                            next,
                            proposed.board,
                            directive,
                            *negative,
                            name,
                            *gap_nm,
                            kept_pairs.get(&directive.id),
                            reusable_pairs.remove(&directive.id),
                            &mut reserved_ids,
                            &mut next_applied.pairs,
                        );
                        self.electrical(&mut requested, &mut electrical, "pair", entry);
                    }
                    Entry::Reference { net } => {
                        self.messages.push(format!("{}: reference {net} UNRESOLVED — connected return copper not verified.", directive.net));
                        self.electrical(&mut requested, &mut electrical, "reference", entry);
                    }
                    Entry::Impedance { target_milliohms } => {
                        self.messages.push(format!(
                            "{}: {target_milliohms} mΩ UNRESOLVED — requires a layer, dielectric data, reference and trace geometry.",
                            directive.net
                        ));
                        self.electrical(&mut requested, &mut electrical, "impedance", entry);
                    }
                }
            }
            if !electrical.entries.is_empty() {
                targets.push(electrical);
            }
        }

        // A net-scoped board rule can also require class membership. Match against the final
        // memberships, including those requested by later entries or later directives.
        for (key @ (directive, kind), (net, value_nm, priority)) in desired_rules {
            affected_nets.insert(net);
            let request = RuleRequest { directive, net, kind, value_nm, priority };
            rules.entry((net, kind)).or_default().push(request);
            self.rule(next, proposed.board, request, kept_rules.get(&key), reusable_rules.remove(&key), &mut next_applied.rules)?;
        }

        if targets != *project.board.electrical_targets {
            for old in project.board.electrical_targets.iter() {
                if !targets.contains(old) {
                    self.messages
                        .push(format!("Replace or clear previous electrical targets for directive {} on {}: {:?}.", old.id, old.net, old.entries));
                }
            }
            Arc::make_mut(&mut next.board).electrical_targets = Arc::new(targets);
            self.changed = true;
        }

        next_applied.rules.sort_by_key(|r| (r.directive, r.property));
        // After release, remaining non-origin copies are manual. Protect them even if an
        // assignment on the original net has just been created again by a new directive.
        if !next_applied.classes.is_empty() {
            let mut manual = BTreeMap::<_, BTreeSet<_>>::new();
            for record in next.net_registry.records.iter().filter(|r| matches!(r.state, crate::nets::State::Active {})) {
                for binding in &record.class_bindings {
                    if binding.origin != record.id {
                        manual.entry((binding.origin, binding.class)).or_default().insert(record.id);
                    }
                }
            }
            for item in &mut next_applied.classes {
                if let Some(copies) = manual.get(&(item.net, item.class)) {
                    item.detached_descendants.clone_from(copies);
                }
            }
        }
        next_applied.classes.sort();
        next_applied.classes.dedup();
        next_applied.pairs.sort_by_key(|p| p.directive);
        if next_applied != *project.board.applied_directives {
            Arc::make_mut(&mut next.board).applied_directives = Arc::new(next_applied);
            self.changed = true;
        }

        if let Err(reason) = design_rules::validate(next, next.design_rules()) {
            self.conflicts.push(reason);
        }
        if let Err(reason) = next.board.applied_directives.validate(next) {
            self.conflicts.push(reason);
        }
        affected_nets.extend(&class_nets);
        self.check_staged_classes(next, &class_nets);
        self.check_staged_rules(next, proposed.board, &affected_nets, &rules);
        self.check_pair_references(next);
        Ok(())
    }

    /// Release unmodified directive-created rules whose owning directive was deleted, dropped the
    /// property, or changed its parameters/target net. Unchanged rules remain in place; manually
    /// modified rules are preserved untouched on the board.
    fn release_rules(
        &mut self,
        next: &mut Project,
        board: Uuid,
        prior: &AppliedDirectives,
        desired: &DesiredRuleMap,
        affected_nets: &mut BTreeSet<Uuid>,
    ) -> (AppliedRuleMap, AppliedRuleMap) {
        let mut kept = BTreeMap::new();
        let mut reusable = BTreeMap::new();
        let mut detach = BTreeSet::new();
        for old in &prior.rules {
            let Some(existing) = next.design_rules().iter().find(|r| r.id == old.rule) else {
                continue;
            };
            let key = (old.directive, old.property);
            if !old.matches_rule(existing, board) {
                if !desired.contains_key(&key) {
                    self.messages.push(format!(
                        "{}: keep manually modified rule {} ({} {} nm) after directive {} removed it.",
                        old.net,
                        existing.id,
                        existing.kind.as_str(),
                        existing.value_nm,
                        old.directive
                    ));
                }
                continue;
            }
            if next.net_registry.canonical_record(old.net).is_some_and(|r| matches!(r.state, crate::nets::State::Active {})) {
                affected_nets.insert(old.net);
            }
            match desired.get(&key) {
                Some(&(net, value_nm, priority)) if net == old.net && value_nm == old.value_nm && priority == old.priority => {
                    kept.insert(key, old.clone());
                }
                Some(_) => {
                    detach.insert(old.rule);
                    reusable.insert(key, old.clone());
                }
                None => {
                    detach.insert(old.rule);
                    self.messages.push(format!(
                        "{}: remove rule {} ({} {} nm, priority {}).",
                        old.net,
                        old.rule,
                        old.property.as_str(),
                        old.value_nm,
                        old.priority
                    ));
                    self.changed = true;
                }
            }
        }
        if !detach.is_empty() {
            Arc::make_mut(&mut next.design_rules).retain(|r| !detach.contains(&r.id));
        }
        (kept, reusable)
    }

    /// Remove directive-created net-class memberships across their origin net and any active
    /// split/merge descendants when no live directive still requests `(origin, class)`, and prune
    /// inherited non-origin copies even when the origin retains its directive.
    /// Manual class assignments (different origin or revoked ownership) are preserved untouched.
    fn release_classes(
        &mut self,
        next: &mut Project,
        prior: &AppliedDirectives,
        desired: &BTreeSet<(Uuid, Uuid)>,
        class_nets: &mut BTreeSet<Uuid>,
    ) -> BTreeSet<(Uuid, Uuid)> {
        let mut owned_all: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
        let mut owned_on_origin: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
        let mut detached = BTreeSet::new();
        for applied in &prior.classes {
            detached.extend(applied.detached_descendants.iter().map(|&net| (net, applied.net, applied.class)));
            owned_all.insert((applied.net, applied.class));
            if !applied.origin_detached {
                owned_on_origin.insert((applied.net, applied.class));
            }
        }
        if owned_all.is_empty() {
            return owned_on_origin;
        }
        let should_remove = |net: Uuid, binding: &ClassBinding| {
            let key = (binding.origin, binding.class);
            if !owned_all.contains(&key) || detached.contains(&(net, binding.origin, binding.class)) {
                return false;
            }
            if binding.origin == net { owned_on_origin.contains(&key) && !desired.contains(&key) } else { true }
        };
        let has_removals = next.net_registry.records.iter().any(|record| {
            matches!(record.state, crate::nets::State::Active {}) && record.class_bindings.iter().any(|binding| should_remove(record.id, binding))
        });
        if has_removals {
            let registry = Arc::make_mut(&mut next.net_registry);
            let records = Arc::make_mut(&mut registry.records);
            for record in records.iter_mut() {
                if !matches!(record.state, crate::nets::State::Active {}) || record.class_bindings.is_empty() {
                    continue;
                }
                let net = record.id;
                let mut removed = Vec::new();
                record.class_bindings.retain(|binding| {
                    if should_remove(net, binding) {
                        removed.push((binding.class, binding.origin));
                        false
                    } else {
                        true
                    }
                });
                if removed.is_empty() {
                    continue;
                }
                class_nets.insert(net);
                let remaining_classes: BTreeSet<Uuid> = record.class_bindings.iter().map(|binding| binding.class).collect();
                let mut announced = BTreeSet::new();
                for (class, origin) in removed {
                    if remaining_classes.contains(&class) {
                        self.messages.push(format!("{net}: remove class {class} from origin {origin} (other origin kept)."));
                    } else if announced.insert(class) {
                        self.messages.push(format!("{net}: remove class {class}."));
                    }
                    self.changed = true;
                }
            }
        }
        owned_on_origin
    }

    /// Release directive-created differential pairs whose owning directive was deleted, dropped the
    /// pair entry, or edited its name/members. Manually edited pairs are preserved untouched.
    fn release_pairs(
        &mut self,
        next: &mut Project,
        prior: &AppliedDirectives,
        desired: &BTreeMap<Uuid, (Uuid, Uuid, &str)>,
    ) -> (AppliedPairMap, AppliedPairMap) {
        let mut kept = BTreeMap::new();
        let mut reusable = BTreeMap::new();
        let mut detach = BTreeSet::new();
        for old in &prior.pairs {
            let Some(existing) = next.differential_pairs().iter().find(|p| p.id == old.pair) else {
                continue;
            };
            match desired.get(&old.directive) {
                Some(&(positive, negative, name)) => {
                    if old.matches_pair(existing) {
                        if positive == old.positive && negative == old.negative && name == old.name {
                            kept.insert(old.directive, old.clone());
                        } else {
                            detach.insert(old.pair);
                            reusable.insert(old.directive, old.clone());
                        }
                    } else if old.matches_pair_fields(existing) && (positive != old.positive || negative != old.negative) {
                        // A topology change put the directive-owned pair into NeedsReview and the
                        // directive was explicitly redirected to active nets.
                        detach.insert(old.pair);
                        reusable.insert(old.directive, old.clone());
                    }
                }
                None => {
                    if old.matches_pair_fields(existing) {
                        detach.insert(old.pair);
                        self.messages.push(format!("Remove pair {} {} (+{}, −{}).", old.name, old.pair, old.positive, old.negative));
                        self.changed = true;
                    } else {
                        self.messages.push(format!("Keep manually modified pair {} after directive {} removed it.", existing.id, old.directive));
                    }
                }
            }
        }
        if !detach.is_empty() {
            Arc::make_mut(&mut Arc::make_mut(&mut next.net_registry).pairs).retain(|p| !detach.contains(&p.id));
        }
        (kept, reusable)
    }

    /// Resolve each class-touched net's final staged class set once so complementary
    /// multi-class directives do not produce order-dependent conflicts.
    fn check_staged_classes(&mut self, next: &Project, class_nets: &BTreeSet<Uuid>) {
        for &net in class_nets {
            let Some(record) = next.net_registry.record(net) else {
                continue;
            };
            let mut classes: Vec<_> = record.class_bindings.iter().map(|b| b.class).collect();
            classes.sort();
            classes.dedup();
            match next.resolve_net_classes(&classes, next.board_target()) {
                Ok(result) => {
                    for conflict in result.conflicts {
                        let message = format!("{net}: {}", conflict.message);
                        if !self.conflicts.contains(&message) {
                            self.conflicts.push(message);
                        }
                    }
                    for setting in result.thermal.conflicts {
                        let message = format!("{net}: conflicting class thermal setting ({}).", setting.as_str());
                        if !self.conflicts.contains(&message) {
                            self.conflicts.push(message);
                        }
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    if !self.conflicts.contains(&message) {
                        self.conflicts.push(message);
                    }
                }
            }
            if let Some(message) = next.working_voltage_conflict(net)
                && !self.conflicts.contains(&message)
            {
                self.conflicts.push(message);
            }
        }
    }

    /// Resolve final staged rules for every affected net across live and full modes so
    /// incompatible dimensions (such as min > max, including across authored class bounds and
    /// scoped rules) and conflicting class sizing targets block full Apply before mutation, while
    /// missing or unverified sizing inputs stay visible as UNRESOLVED warnings.
    fn check_staged_rules(
        &mut self,
        next: &Project,
        board: Uuid,
        affected_nets: &BTreeSet<Uuid>,
        rules: &BTreeMap<(Uuid, Property), Vec<RuleRequest>>,
    ) {
        let mut seen = BTreeSet::new();
        for &net in affected_nets {
            let authored_class_values = self.authored_class_values(next, net);
            let mut derived_checked = false;
            for mode in [Mode::Live, Mode::Full] {
                let mut combined = authored_class_values.clone();
                for kind in RULE_KINDS {
                    match next.resolve_design_rule(board, Some(net), kind, mode) {
                        Ok(resolution) => {
                            if let (Some(winner), Some(requests)) = (resolution.winner, rules.get(&(net, kind))) {
                                for &request in requests {
                                    self.check_override(request, winner, mode);
                                }
                            }
                            if kind == Property::MinTrackWidthNm && !derived_checked {
                                derived_checked = true;
                                if let Some(derived) = &resolution.derived {
                                    self.record_derived_width(net, derived);
                                }
                            }
                            if let Some(value_nm) = resolution.value_nm.or_else(|| resolution.winner.map(|rule| rule.value_nm)) {
                                combined
                                    .entry(kind)
                                    .and_modify(|existing| {
                                        *existing = if kind.is_preference() {
                                            value_nm
                                        } else if kind.is_maximum() {
                                            (*existing).min(value_nm)
                                        } else {
                                            (*existing).max(value_nm)
                                        };
                                    })
                                    .or_insert(value_nm);
                            }
                            for conflict in resolution.conflicts {
                                if seen.insert((net, conflict.properties.clone(), conflict.message)) {
                                    let dims: Vec<_> = conflict.properties.iter().map(|p| p.as_str()).collect();
                                    self.conflicts.push(format!("{net}: {} ({})", conflict.message, dims.join(", ")));
                                }
                            }
                        }
                        Err(error) => {
                            let message = format!("{net}: {error}");
                            if !self.conflicts.contains(&message) {
                                self.conflicts.push(message);
                            }
                        }
                    }
                }
                for (properties, message) in crate::net_classes::relationships(&combined) {
                    if seen.insert((net, properties.clone(), message)) {
                        let dims: Vec<_> = properties.iter().map(|p| p.as_str()).collect();
                        self.conflicts.push(format!("{net}: {message} ({})", dims.join(", ")));
                    }
                }
            }
        }
    }

    /// Collect effective dimensional values explicitly authored by the net's final staged classes
    /// (excluding board defaults and built-ins) for cross-checking against scoped design rules.
    fn authored_class_values(&self, next: &Project, net: Uuid) -> BTreeMap<Property, i64> {
        let Some(record) = next.net_registry.record(net) else {
            return BTreeMap::new();
        };
        let mut classes: Vec<_> = record.class_bindings.iter().map(|b| b.class).collect();
        classes.sort();
        classes.dedup();
        if classes.is_empty() {
            return BTreeMap::new();
        }
        let Ok(result) = next.resolve_net_classes(&classes, next.board_target()) else {
            return BTreeMap::new();
        };
        let mut values = BTreeMap::new();
        for (property, value) in result.values {
            let Some(value_nm) = value else {
                continue;
            };
            let has_class = result
                .contributions
                .get(&property)
                .is_some_and(|list| list.iter().any(|c| matches!(c.source, crate::net_classes::Source::Class { .. })));
            if has_class {
                values.insert(property, value_nm);
            }
        }
        values
    }

    /// Surface the staged minimum-width derived status once per affected net. Conflicting class
    /// sizing targets block full Apply; missing, unreviewed or layer-dependent inputs stay
    /// visible as UNRESOLVED warnings without blocking ordinary unverified transfer.
    fn record_derived_width(&mut self, net: Uuid, derived: &Value) {
        let source = if let Some(classes) = derived["source"]["net_classes"].as_array() {
            let ids: Vec<_> = classes.iter().filter_map(Value::as_str).collect();
            match ids.as_slice() {
                [] => "net classes".to_owned(),
                [only] => format!("class {only}"),
                many => format!("classes {}", many.join(", ")),
            }
        } else if let Some(owner) = derived["source"]["net"].as_str() {
            format!("net {owner}")
        } else {
            "authored intent".to_owned()
        };
        match derived["status"].as_str() {
            Some("conflicting_classes") => {
                self.conflicts.push(format!(
                    "{net}: conflicting current/temperature sizing targets across {source}; set matching class inputs or an explicit net intent."
                ));
            }
            Some("incomplete_intent") => {
                let missing = match (derived["current_a"].is_null(), derived["rise_k"].is_null()) {
                    (true, false) => "maximum_continuous_current",
                    (false, true) => "allowed_temperature_rise",
                    _ => "maximum_continuous_current and allowed_temperature_rise",
                };
                self.messages.push(format!("{net}: min_track_width_nm sizing UNRESOLVED ({source}) — missing {missing}."));
            }
            Some("layer_required") => {
                let current = derived["current_a"].as_str().unwrap_or("?");
                let rise = derived["rise_k"].as_str().unwrap_or("?");
                self.messages.push(format!(
                    "{net}: min_track_width_nm sizing ({current} A, {rise} K, {source}) UNRESOLVED — needs copper layer and stackup thickness."
                ));
            }
            Some("needs_review") => {
                self.messages.push(format!("{net}: min_track_width_nm sizing UNRESOLVED ({source}) — sizing intent needs review after net split."));
            }
            Some(status) => {
                self.messages.push(format!("{net}: min_track_width_nm sizing UNRESOLVED ({source}) — {status}."));
            }
            None => {}
        }
    }

    /// Reject any staged reference that names a member of the same final staged differential pair,
    /// regardless of directive or entry order.
    fn check_pair_references(&mut self, next: &Project) {
        for target in next.board.electrical_targets.iter() {
            for entry in &target.entries {
                if let Entry::Reference { net } = entry
                    && let Some(pair) = next.differential_pairs().iter().find(|pair| {
                        let members = [pair.positive, pair.negative];
                        members.contains(&target.net) && members.contains(net)
                    })
                {
                    self.conflicts
                        .push(format!("Directive {}: net {} cannot use pair {} member {net} as its reference.", target.id, target.net, pair.id));
                }
            }
        }
    }

    /// Keep one electrical target per net and kind; a differing repeat is a conflict.
    fn electrical<'a>(
        &mut self,
        requested: &mut BTreeMap<(Uuid, &'static str), &'a Entry>,
        electrical: &mut Directive,
        kind: &'static str,
        entry: &'a Entry,
    ) {
        if requested.insert((electrical.net, kind), entry).is_some_and(|old| old != entry) {
            self.conflicts.push(format!("Conflicting {kind} targets on net {}.", electrical.net));
        }
        electrical.entries.push(entry.clone());
    }

    /// A higher-priority rule may tighten a limit, but not silently relax it or substitute a
    /// different preference. Use the shared resolver's authored winner for the mode under review.
    fn check_override(&mut self, request: RuleRequest, winner: &Rule, mode: Mode) {
        let RuleRequest { directive, net, kind, value_nm, priority } = request;
        if winner.priority <= priority || winner.value_nm == value_nm {
            return;
        }
        let detail = format!(
            "Directive {directive} on {net}: {} {value_nm} nm (priority {priority}) overridden in {mode:?} by rule {} ({} nm, priority {}).",
            kind.as_str(),
            winner.id,
            winner.value_nm,
            winner.priority
        );
        let weaker = if kind.is_maximum() { winner.value_nm > value_nm } else { winner.value_nm < value_nm };
        if kind.is_preference() || weaker {
            self.conflicts.push(format!("{detail} Reconcile the values or priorities before Apply."));
        } else {
            self.messages.push(detail);
        }
    }

    fn rule(
        &mut self,
        next: &mut Project,
        board: Uuid,
        request: RuleRequest,
        kept: Option<&AppliedRule>,
        reusable: Option<AppliedRule>,
        next_applied: &mut Vec<AppliedRule>,
    ) -> Result<(), CommandError> {
        let RuleRequest { directive, net, kind, value_nm, priority } = request;
        let scope = Scope { boards: Some(vec![board]), nets: Some(vec![net]), net_classes: None };
        let classes = next.net_registry.record(net).into_iter().flat_map(|r| r.class_bindings.iter().map(|b| b.class)).collect();
        if let Some(old) = kept {
            next_applied.push(old.clone());
        }
        let mut found = None;
        for rule in next.design_rules().iter().filter(|r| {
            r.kind == kind && r.priority == priority && r.scope.level() == design_rules::Level::Net && r.scope.matches(board, Some(net), &classes)
        }) {
            if rule.value_nm != value_nm || !rule.enabled.live || !rule.enabled.full {
                self.conflicts.push(format!(
                    "Directive {directive} on {net}: {} {value_nm} nm conflicts with rule {} ({} nm, priority {priority}, live={}, full={}); review its value and enablement.",
                    kind.as_str(),
                    rule.id,
                    rule.value_nm,
                    rule.enabled.live,
                    rule.enabled.full
                ));
                return Ok(());
            }
            if rule.scope == scope {
                found = Some(rule.id);
            }
        }
        if let Some(old) = kept {
            self.messages.push(format!("{net}: keep rule {} ({} {value_nm} nm, priority {priority}).", old.rule, kind.as_str()));
        } else if let Some(id) = found {
            if let Some(old) = reusable {
                self.messages.push(format!(
                    "{}: remove rule {} ({} {} nm, priority {}).",
                    old.net,
                    old.rule,
                    old.property.as_str(),
                    old.value_nm,
                    old.priority
                ));
                self.changed = true;
            }
            self.messages.push(format!("{net}: keep rule {id} ({} {value_nm} nm, priority {priority}).", kind.as_str()));
        } else if let Some(old) = reusable {
            let Some(revision) = old.revision.checked_add(1) else {
                self.conflicts.push(format!("{net}: design rule {} revision exhausted.", old.rule));
                return Ok(());
            };
            let id = old.rule;
            let name = AppliedRule::generated_name(directive, kind);
            let rule = Rule { id, revision, name, kind, scope, value_nm, priority, enabled: Enabled { live: true, full: true } };
            let rules = Arc::make_mut(&mut next.design_rules);
            rules.insert(rules.partition_point(|r| r.id < id), Arc::new(rule));
            next_applied.push(AppliedRule { directive, property: kind, rule: id, net, value_nm, priority, revision });
            self.messages.push(format!("{net}: update rule {id} ({} {value_nm} nm, priority {priority}).", kind.as_str()));
            self.changed = true;
        } else if next.design_rules().len() >= design_rules::MAX_RULES {
            self.conflicts.push(format!("{net}: no space for another design rule."));
        } else {
            let candidate = derived_uuid(b"pcbcraft:directive-rule:1\0", |hash| {
                hash.update(next.id().as_bytes());
                hash.update(board.as_bytes());
                hash.update(directive.as_bytes());
                hash.update(net.as_bytes());
                hash.update(kind.as_str().as_bytes());
                hash.update(b"\0");
                hash.update(value_nm.to_le_bytes());
                hash.update(priority.to_le_bytes());
            });
            let id = if next.design_rules().binary_search_by_key(&candidate, |r| r.id).is_ok() { crate::fresh_id()? } else { candidate };
            let name = AppliedRule::generated_name(directive, kind);
            let rule = Rule { id, revision: 1, name, kind, scope, value_nm, priority, enabled: Enabled { live: true, full: true } };
            let rules = Arc::make_mut(&mut next.design_rules);
            rules.insert(rules.partition_point(|r| r.id < id), Arc::new(rule));
            next_applied.push(AppliedRule { directive, property: kind, rule: id, net, value_nm, priority, revision: 1 });
            self.messages.push(format!("{net}: create rule {id} ({} {value_nm} nm, priority {priority}).", kind.as_str()));
            self.changed = true;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn membership(
        &mut self,
        next: &mut Project,
        directive: Uuid,
        net: Uuid,
        class: Uuid,
        prior_owned: &BTreeSet<(Uuid, Uuid)>,
        newly_created: &mut BTreeSet<(Uuid, Uuid)>,
        next_applied: &mut Vec<AppliedClass>,
    ) {
        let registry = Arc::make_mut(&mut next.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        let Ok(index) = records.binary_search_by_key(&net, |r| r.id) else {
            self.conflicts.push(format!("Missing net {net} for class {class}."));
            return;
        };
        let bindings = &mut records[index].class_bindings;
        if bindings.iter().any(|b| b.class == class) {
            self.messages.push(format!("{net}: keep class {class}."));
            if (prior_owned.contains(&(net, class)) || newly_created.contains(&(net, class)))
                && bindings.iter().any(|b| b.class == class && b.origin == net)
            {
                next_applied.push(AppliedClass { directive, net, class, origin_detached: false, detached_descendants: BTreeSet::new() });
            }
        } else {
            bindings.push(ClassBinding { class, origin: net });
            bindings.sort();
            newly_created.insert((net, class));
            next_applied.push(AppliedClass { directive, net, class, origin_detached: false, detached_descendants: BTreeSet::new() });
            self.messages.push(format!("{net}: assign class {class}."));
            self.changed = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pair(
        &mut self,
        next: &mut Project,
        board: Uuid,
        directive: &Directive,
        negative: Uuid,
        name: &str,
        gap: i64,
        kept: Option<&AppliedPair>,
        reusable: Option<AppliedPair>,
        reserved_ids: &mut BTreeSet<Uuid>,
        next_applied: &mut Vec<AppliedPair>,
    ) {
        let positive = directive.net;
        let directive = directive.id;
        if let Some(old) = kept {
            self.messages.push(format!("Keep pair {name} {} (+{positive}, −{negative}); target gap {gap} nm.", old.pair));
            next_applied.push(old.clone());
            return;
        }
        let members = [positive, negative];
        if let Some(pair) = next.differential_pairs().iter().find(|p| members.contains(&p.positive) || members.contains(&p.negative)) {
            if pair.positive != positive || pair.negative != negative || pair.name != name || !matches!(pair.state, crate::nets::PairState::Active {})
            {
                self.conflicts.push(format!("{name} (+{positive}, −{negative}) conflicts with pair {}.", pair.id));
            } else {
                if let Some(old) = reusable {
                    self.messages.push(format!("Remove pair {} {} (+{}, −{}).", old.name, old.pair, old.positive, old.negative));
                    self.changed = true;
                }
                self.messages.push(format!("Keep pair {name} {} (+{positive}, −{negative}); target gap {gap} nm.", pair.id));
            }
        } else if let Some(old) = reusable {
            let id = old.pair;
            let pairs = Arc::make_mut(&mut Arc::make_mut(&mut next.net_registry).pairs);
            let pair = Pair { id, positive, negative, name: name.into(), state: Default::default() };
            pairs.insert(pairs.partition_point(|p| p.id < id), Arc::new(pair));
            next_applied.push(AppliedPair { directive, pair: id, positive, negative, name: name.into() });
            self.messages.push(format!("Update pair {name} {id} (+{positive}, −{negative}); target gap {gap} nm."));
            self.changed = true;
        } else if next.differential_pairs().len() >= crate::nets::MAX_PAIRS {
            self.conflicts.push(format!("{name}: differential pair registry is full."));
        } else {
            // Keep the original derivation for the first choice. Retry deterministically so
            // reopening or previewing again cannot change the proposed replacement identity.
            let candidate = |attempt: u8| {
                derived_uuid(b"pcbcraft:directive-pair:1\0", |hash| {
                    hash.update(next.id().as_bytes());
                    hash.update(board.as_bytes());
                    hash.update(directive.as_bytes());
                    hash.update(positive.as_bytes());
                    hash.update(negative.as_bytes());
                    if attempt != 0 {
                        hash.update([attempt]);
                    }
                })
            };
            let Some(id) = (0..=u8::MAX).map(candidate).find(|id| reserved_ids.insert(*id)) else {
                self.conflicts.push(format!("{name}: no unused directive pair UUID; review reserved pair identities."));
                return;
            };
            let pairs = Arc::make_mut(&mut Arc::make_mut(&mut next.net_registry).pairs);
            let pair = Pair { id, positive, negative, name: name.into(), state: Default::default() };
            pairs.insert(pairs.partition_point(|p| p.id < id), Arc::new(pair));
            next_applied.push(AppliedPair { directive, pair: id, positive, negative, name: name.into() });
            self.messages.push(format!("Create pair {name} {id} (+{positive}, −{negative}); target gap {gap} nm."));
            self.changed = true;
        }
    }
}
