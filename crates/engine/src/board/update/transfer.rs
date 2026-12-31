//! Resolve requests against proposed terminal membership, never display names. Only the
//! complete board proposal can accept directives; narrower ECOs leave them for another review.
use super::Baseline;
use crate::{
    CommandError, Project,
    design_rules::{self, Enabled, Mode, RULE_KINDS, Rule, Scope},
    directives::{Directive, Entry},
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
        let mut targets = Vec::new();
        let mut requested = BTreeMap::new();
        let mut affected_nets = BTreeSet::new();
        let mut class_nets = BTreeSet::new();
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
            let mut electrical = directive.clone();
            electrical.entries.clear();
            for entry in &directive.entries {
                match entry {
                    Entry::Rule { property, value_nm, priority } => {
                        affected_nets.insert(directive.net);
                        self.rule(next, proposed.board, directive, *property, *value_nm, *priority)?;
                    }
                    Entry::Class { class } => {
                        affected_nets.insert(directive.net);
                        class_nets.insert(directive.net);
                        self.membership(next, directive.net, *class);
                    }
                    Entry::Pair { negative, name, gap_nm } => {
                        self.pair(next, proposed.board, directive, *negative, name, *gap_nm)?;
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
        if let Err(reason) = design_rules::validate(next, next.design_rules()) {
            self.conflicts.push(reason);
        }
        self.check_staged_classes(next, &class_nets);
        self.check_staged_rules(next, proposed.board, &affected_nets);
        self.check_pair_references(next);
        Ok(())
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
    fn check_staged_rules(&mut self, next: &Project, board: Uuid, affected_nets: &BTreeSet<Uuid>) {
        let mut seen = BTreeSet::new();
        for &net in affected_nets {
            let authored_class_values = self.authored_class_values(next, net);
            let mut derived_checked = false;
            for mode in [Mode::Live, Mode::Full] {
                let mut combined = authored_class_values.clone();
                for kind in RULE_KINDS {
                    match next.resolve_design_rule(board, Some(net), kind, mode) {
                        Ok(resolution) => {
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

    fn rule(
        &mut self,
        next: &mut Project,
        board: Uuid,
        directive: &Directive,
        kind: Property,
        value_nm: i64,
        priority: u32,
    ) -> Result<(), CommandError> {
        let net = directive.net;
        let scope = Scope { boards: Some(vec![board]), nets: Some(vec![net]), net_classes: None };
        let mut found = None;
        for rule in next.design_rules().iter().filter(|r| {
            r.kind == kind
                && r.priority == priority
                && r.scope.nets.as_ref().is_some_and(|ids| ids.binary_search(&net).is_ok())
                && r.scope.boards.as_ref().is_none_or(|ids| ids.binary_search(&board).is_ok())
                && r.scope.net_classes.is_none()
        }) {
            if rule.value_nm != value_nm || !rule.enabled.live || !rule.enabled.full {
                self.conflicts.push(format!(
                    "{net}: {} {value_nm} nm conflicts with rule {} ({} nm, priority {priority}); review its value and enablement.",
                    kind.as_str(),
                    rule.id,
                    rule.value_nm
                ));
                return Ok(());
            }
            if rule.scope == scope {
                found = Some(rule.id);
            }
        }
        if let Some(id) = found {
            self.messages.push(format!("{net}: keep rule {id} ({} {value_nm} nm, priority {priority}).", kind.as_str()));
        } else if next.design_rules().len() >= design_rules::MAX_RULES {
            self.conflicts.push(format!("{net}: no space for another design rule."));
        } else {
            let candidate = derived_uuid(b"pcbcraft:directive-rule:1\0", |hash| {
                hash.update(next.id().as_bytes());
                hash.update(board.as_bytes());
                hash.update(directive.id.as_bytes());
                hash.update(net.as_bytes());
                hash.update(kind.as_str().as_bytes());
                hash.update(b"\0");
                hash.update(value_nm.to_le_bytes());
                hash.update(priority.to_le_bytes());
            });
            let id = if next.design_rules().binary_search_by_key(&candidate, |r| r.id).is_ok() { crate::fresh_id()? } else { candidate };
            let name = format!("Schematic {} {}", directive.id, kind.as_str());
            let rule = Rule { id, revision: 1, name, kind, scope, value_nm, priority, enabled: Enabled { live: true, full: true } };
            let rules = Arc::make_mut(&mut next.design_rules);
            rules.insert(rules.partition_point(|r| r.id < id), Arc::new(rule));
            self.messages.push(format!("{net}: create rule {id} ({} {value_nm} nm, priority {priority}).", kind.as_str()));
            self.changed = true;
        }
        Ok(())
    }

    fn membership(&mut self, next: &mut Project, net: Uuid, class: Uuid) {
        let registry = Arc::make_mut(&mut next.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        let Ok(index) = records.binary_search_by_key(&net, |r| r.id) else {
            self.conflicts.push(format!("Missing net {net} for class {class}."));
            return;
        };
        let bindings = &mut records[index].class_bindings;
        if bindings.iter().any(|b| b.class == class) {
            self.messages.push(format!("{net}: keep class {class}."));
        } else {
            bindings.push(ClassBinding { class, origin: net });
            bindings.sort();
            self.messages.push(format!("{net}: assign class {class}."));
            self.changed = true;
        }
    }

    fn pair(&mut self, next: &mut Project, board: Uuid, directive: &Directive, negative: Uuid, name: &str, gap: i64) -> Result<(), CommandError> {
        let positive = directive.net;
        let members = [positive, negative];
        if let Some(pair) = next.differential_pairs().iter().find(|p| members.contains(&p.positive) || members.contains(&p.negative)) {
            if pair.positive != positive || pair.negative != negative || pair.name != name {
                self.conflicts.push(format!("{name} (+{positive}, −{negative}) conflicts with pair {}.", pair.id));
            } else {
                self.messages.push(format!("Keep pair {name} {} (+{positive}, −{negative}); target gap {gap} nm.", pair.id));
            }
        } else {
            let candidate = derived_uuid(b"pcbcraft:directive-pair:1\0", |hash| {
                hash.update(next.id().as_bytes());
                hash.update(board.as_bytes());
                hash.update(directive.id.as_bytes());
                hash.update(positive.as_bytes());
                hash.update(negative.as_bytes());
            });
            let collision =
                next.net_registry.record(candidate).is_some() || next.differential_pairs().binary_search_by_key(&candidate, |p| p.id).is_ok();
            let id = if collision { crate::nets::new_pair_id()? } else { candidate };
            let pairs = Arc::make_mut(&mut Arc::make_mut(&mut next.net_registry).pairs);
            let pair = Pair { id, positive, negative, name: name.into(), state: Default::default() };
            pairs.insert(pairs.partition_point(|p| p.id < id), Arc::new(pair));
            self.messages.push(format!("Create pair {name} {id} (+{positive}, −{negative}); target gap {gap} nm."));
            self.changed = true;
        }
        Ok(())
    }
}
