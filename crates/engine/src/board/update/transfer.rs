//! Resolve requests against proposed terminal membership, never display names. Only the
//! complete board proposal can accept directives; narrower ECOs leave them for another review.
use super::Baseline;
use crate::{
    CommandError, Project,
    design_rules::{self, Enabled, Rule, Scope},
    directives::{Directive, Entry},
    nets::{ClassBinding, Pair},
};
use serde::Serialize;
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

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
                        self.rule(next, proposed.board, directive, *property, *value_nm, *priority)?;
                    }
                    Entry::Class { class } => self.membership(next, directive.net, *class),
                    Entry::Pair { negative, name, gap_nm } => {
                        self.pair(next, directive.net, *negative, name, *gap_nm)?;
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
        Ok(())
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
        kind: crate::net_classes::Property,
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
            let id = crate::fresh_id()?;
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
        let mut classes: Vec<_> = bindings.iter().map(|b| b.class).collect();
        classes.dedup();
        match next.resolve_net_classes(&classes, next.board_target()) {
            Ok(result) => self.conflicts.extend(result.conflicts.iter().map(|c| format!("{net}: {}", c.message))),
            Err(error) => self.conflicts.push(error.to_string()),
        }
    }

    fn pair(&mut self, next: &mut Project, positive: Uuid, negative: Uuid, name: &str, gap: i64) -> Result<(), CommandError> {
        let members = [positive, negative];
        if let Some(pair) = next.differential_pairs().iter().find(|p| members.contains(&p.positive) || members.contains(&p.negative)) {
            if pair.positive != positive || pair.negative != negative || pair.name != name {
                self.conflicts.push(format!("{name} (+{positive}, −{negative}) conflicts with pair {}.", pair.id));
            } else {
                self.messages.push(format!("Keep pair {name} {} (+{positive}, −{negative}); target gap {gap} nm.", pair.id));
            }
        } else {
            let id = crate::nets::new_pair_id()?;
            let pairs = Arc::make_mut(&mut Arc::make_mut(&mut next.net_registry).pairs);
            let pair = Pair { id, positive, negative, name: name.into(), state: Default::default() };
            pairs.insert(pairs.partition_point(|p| p.id < id), Arc::new(pair));
            self.messages.push(format!("Create pair {name} {id} (+{positive}, −{negative}); target gap {gap} nm."));
            self.changed = true;
        }
        Ok(())
    }
}
