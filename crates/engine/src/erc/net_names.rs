//! Net name conflicts: one connected net that carries more than one authored name.
//!
//! Connectivity picks the UTF-8 bytewise smallest name (see `docs/schematic/net-labels.md`).
//! This rule reports conflicts without changing the net's name or connectivity. It counts
//! local and global text labels and definition-declared power terminals. A hierarchical
//! interface name can still win in the graph without counting as a conflict name.

use crate::{
    Project, SheetTarget,
    no_connect::Appearance,
    schematic::{Connectivity, Point, Terminal, WireEndpoint, wiring::PinNumber},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Finding rule for a net with two or more different authored names.
pub const MULTIPLE_NAMES: &str = "multiple_net_names";
/// How the connectivity graph picks the underlying name for a net's display.
pub const RESOLUTION: &str = "bytewise_smallest_name";
/// Detailed findings kept per report; the totals still count every finding.
pub(super) const MAX_FINDINGS: usize = 256;
/// Distinct names listed per finding.
pub(super) const MAX_NAMES: usize = 64;
/// Placements listed per name.
pub(super) const MAX_PLACEMENTS: usize = 16;
/// Detailed accepted net ties kept per report; `total_net_ties` still counts every tie.
pub(super) const MAX_NET_TIES: usize = 256;
/// Distinct joined schematic nets listed per accepted net tie.
pub(super) const MAX_TIE_NETS: usize = 64;
/// Placed symbol appearances listed per accepted net tie.
pub(super) const MAX_TIE_APPEARANCES: usize = 16;

/// Where an authored name comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A sheet-scoped text label.
    Local,
    /// A global text label.
    Global,
    /// A power symbol's declared terminal, named by the component's Value.
    Power,
}

/// One drawing of an authored name: its sheet, object and electrical anchor.
#[derive(Clone, Debug, Serialize)]
pub struct Placement {
    pub source: Source,
    pub sheet: SheetTarget,
    /// The net label (`net-label-N`) or power symbol identity to select.
    pub object: String,
    pub at: Point,
}

/// One authored name on the net and where it is placed.
#[derive(Clone, Debug, Serialize)]
pub struct NameUse {
    pub name: String,
    pub placements: Vec<Placement>,
    pub total_placements: usize,
}

/// A net with more than one authored name. Keys use the net's qualified display name, which
/// is unique in the project, never report ordering.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub key: String,
    pub rule: &'static str,
    pub severity: &'static str,
    /// The net's qualified display name, as the Net Inspector shows it.
    pub net: String,
    /// The name connectivity chose for the net, before display qualification.
    pub resolved_name: String,
    /// The rule that chose `resolved_name`.
    pub resolution: &'static str,
    pub names: Vec<NameUse>,
    pub total_names: usize,
}

/// One distinct schematic net joined by an accepted footprint net tie.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TiedNet {
    /// The net's qualified display name, as the Net Inspector shows it.
    pub net: String,
    /// The name connectivity chose for the net, before display qualification.
    pub resolved_name: String,
}

/// An accepted declared footprint net tie joining two or more distinct schematic nets.
/// Informational only: never counted in `findings`, `total_findings`, or `total_errors`.
#[derive(Clone, Debug, Serialize)]
pub struct NetTie {
    /// Stable component identity (`component-N`).
    pub part: String,
    /// Component designator.
    pub reference: String,
    /// Declared net-tie group ID from `FootprintDefinition.net_ties`.
    pub group: String,
    /// Deterministically sorted distinct joined schematic nets (capped at `MAX_TIE_NETS`).
    pub nets: Vec<TiedNet>,
    /// Exact count of distinct schematic nets joined by this tie group.
    pub total_nets: usize,
    /// Bounded navigable schematic appearances of the component's placed symbol(s).
    pub appearances: Vec<Appearance>,
}

/// The net-name rule's results, in key order.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub total_findings: usize,
    /// Informational accepted declared footprint net ties joining two or more distinct schematic nets.
    pub net_ties: Vec<NetTie>,
    /// Exact count of accepted declared net ties, including any omitted beyond `MAX_NET_TIES`.
    pub total_net_ties: usize,
    /// Whether any list (findings, names, placements, net_ties, tied nets or appearances) omits
    /// entries its total counts.
    pub truncated: bool,
    /// Whether any retained net tie omitted symbol appearances beyond `MAX_TIE_APPEARANCES`.
    /// Omitted from JSON because `truncated` already summarizes all omissions on the wire.
    #[serde(skip)]
    pub tie_appearances_truncated: bool,
}

impl Report {
    /// Whether any conflict finding, authored name or name placement was omitted.
    pub fn findings_truncated(&self) -> bool {
        self.findings.len() < self.total_findings
            || self.findings.iter().any(|finding| {
                finding.names.len() < finding.total_names || finding.names.iter().any(|usage| usage.placements.len() < usage.total_placements)
            })
    }

    /// Whether any accepted net tie, tied net or symbol appearance was omitted.
    pub fn net_ties_truncated(&self) -> bool {
        self.tie_appearances_truncated
            || self.net_ties.len() < self.total_net_ties
            || self.net_ties.iter().any(|tie| tie.nets.len() < tie.total_nets)
    }
}

fn pin_position(symbol: &crate::schematic::SymbolPlacement, offset: Point) -> Point {
    let (x, y) = crate::schematic::place(offset.x_nm, offset.y_nm, symbol.turns(), symbol.is_mirrored());
    Point { x_nm: symbol.position.x_nm + x, y_nm: symbol.position.y_nm + y }
}

/// Every authored name anchor in the project, keyed by its graph endpoint. Labels and power
/// terminals are read sheet by sheet so each placement keeps its own sheet address.
pub(super) fn authored_names(project: &Project) -> (BTreeMap<WireEndpoint, (String, Placement)>, bool) {
    let mut names = BTreeMap::new();
    let mut first: Option<String> = None;
    let mut multiple = false;
    let mut note = |name: &str| {
        if !multiple {
            match first.as_deref() {
                None => first = Some(name.to_owned()),
                Some(prev) if prev != name => multiple = true,
                Some(_) => {}
            }
        }
    };
    for sheet in project.sheets.iter() {
        let target = SheetTarget { project: project.id(), sheet: sheet.sheet_id };
        for label in sheet.net_labels.iter().filter(|label| label.style.contact()) {
            let source = if label.style.global() { Source::Global } else { Source::Local };
            let placement = Placement { source, sheet: target, object: label.object_id(), at: label.at };
            let resolved = project.resolved_net_name_on_sheet(target, &label.name);
            note(&resolved);
            names.insert(WireEndpoint::NetLabel(label.id), (resolved.into_owned(), placement));
        }
        for symbol in sheet.symbols.iter() {
            let Some(number) = symbol.definition.power_terminal() else { continue };
            let Some(index) = symbol.unit_definition().pin_index(number) else { continue };
            let Some(component) = project.components.get(&symbol.component) else { continue };
            let pin = &symbol.unit_definition().pins()[index];
            let Some(pin_number) = PinNumber::new(&pin.number) else { continue };
            let end = WireEndpoint::Terminal(Terminal::with_number(symbol.ordinal, pin_number));
            let placement = Placement { source: Source::Power, sheet: target, object: symbol.id(), at: pin_position(symbol, pin.offset) };
            let resolved = project.resolved_net_name_on_sheet(target, component.value());
            note(&resolved);
            names.insert(end, (resolved.into_owned(), placement));
        }
    }
    (names, multiple)
}

/// Fast check whether any pinned footprint definition in the project declares net ties.
fn has_any_net_tie_definition(project: &Project) -> bool {
    project.schematic_packages.definitions.values().any(|def| !def.net_ties.is_empty())
        || project.board.definitions.values().any(|def| !def.net_ties.is_empty())
}

/// Report every net of `graph` whose authored names differ, sorted by key, and list accepted
/// declared footprint net ties that join two or more distinct schematic nets. Nets with one
/// name, or only port names, are not conflicts. Read-only; lists are bounded and `truncated`
/// says when any list was cut.
pub(super) fn evaluate(project: &Project) -> Report {
    let (anchors, multiple) = authored_names(project);
    let tie_assignments: Vec<_> = if has_any_net_tie_definition(project) {
        project
            .effective_package_assignments()
            .into_iter()
            .filter(|(component, assignment)| {
                project.components.contains_key(component)
                    && project.assignment_definition(&assignment.key()).is_some_and(|def| !def.net_ties.is_empty())
            })
            .collect()
    } else {
        Vec::new()
    };
    if !multiple && tie_assignments.is_empty() {
        return Report::default();
    }
    let graph = project.borrowed_electrical_connectivity();
    let mut findings = Vec::new();
    let mut total_findings = 0;
    let mut truncated = false;
    if multiple {
        let mut kept = BTreeSet::new();
        for index in 0..graph.nets.len() {
            // Classify the net without allocating a finding or collecting all its members.
            let mut first = None;
            for end in graph.endpoints(index) {
                let Some((name, _)) = anchors.get(&end) else { continue };
                if first.is_some_and(|first| first != name) {
                    total_findings += 1;
                    let (_, net) = names_for(graph, index);
                    let key = format!("{MULTIPLE_NAMES}/{}", crate::nets::display::token(net));
                    kept.insert((key, index));
                    if kept.len() > MAX_FINDINGS {
                        kept.pop_last();
                    }
                    break;
                }
                first = Some(name);
            }
        }
        findings.reserve(kept.len());
        truncated |= total_findings > kept.len();
        for (key, index) in kept {
            let mut counts = BTreeMap::<&str, usize>::new();
            for end in graph.endpoints(index) {
                if let Some((name, _)) = anchors.get(&end) {
                    *counts.entry(name).or_default() += 1;
                }
            }
            let total_names = counts.len();
            truncated |= total_names > MAX_NAMES;
            let mut uses: BTreeMap<_, _> =
                counts.into_iter().take(MAX_NAMES).map(|(name, count)| (name, (count, Vec::<&Placement>::new()))).collect();
            for end in graph.endpoints(index) {
                let Some((name, placement)) = anchors.get(&end) else { continue };
                let Some((_, placements)) = uses.get_mut(name.as_str()) else { continue };
                push_bounded_placement(placements, placement);
            }
            let names = uses
                .into_iter()
                .map(|(name, (total_placements, placements))| {
                    truncated |= total_placements > placements.len();
                    NameUse { name: name.to_owned(), placements: placements.into_iter().cloned().collect(), total_placements }
                })
                .collect();
            let (resolved_name, net) = names_for(graph, index);
            findings.push(Finding {
                key,
                rule: MULTIPLE_NAMES,
                severity: "warning",
                net: net.to_owned(),
                resolved_name: resolved_name.to_owned(),
                resolution: RESOLUTION,
                names,
                total_names,
            });
        }
    }
    let mut net_ties = Vec::new();
    let mut total_net_ties = 0;
    let mut tie_appearances_truncated = false;
    if !tie_assignments.is_empty() {
        let mut symbol_locations: Option<BTreeMap<u64, (usize, usize)>> = None;
        for (component, assignment) in tie_assignments {
            let Some(part) = project.components.get(&component) else { continue };
            let Some(definition) = project.assignment_definition(&assignment.key()) else { continue };
            let mut pad_to_terminal = BTreeMap::new();
            for (terminal_id, pad_ids) in &assignment.mapping {
                for pad in pad_ids.pads() {
                    pad_to_terminal.insert(pad.as_str(), terminal_id.as_str());
                }
            }
            let mut groups: Vec<_> = definition.net_ties.iter().collect();
            groups.sort_by(|a, b| a.id.cmp(&b.id));
            for group in groups {
                let full_detail = net_ties.len() < MAX_NET_TIES;
                let mut net_indices = BTreeSet::new();
                let mut first_net = None;
                let mut qualifies = false;
                for pad in &group.pads {
                    let Some(&terminal_id) = pad_to_terminal.get(pad.as_str()) else { continue };
                    for terminal in project.component_terminals(component, terminal_id) {
                        let Some(net_idx) = graph.net_index_for(terminal) else { continue };
                        if graph.borrowed_net_name(net_idx).is_none() {
                            continue;
                        }
                        if full_detail {
                            net_indices.insert(net_idx);
                        } else if first_net.is_some_and(|first| first != net_idx) {
                            qualifies = true;
                            break;
                        } else if first_net.is_none() {
                            first_net = Some(net_idx);
                        }
                    }
                    if !full_detail && qualifies {
                        break;
                    }
                }
                if !full_detail {
                    if qualifies {
                        total_net_ties += 1;
                        truncated = true;
                    }
                    continue;
                }
                let total_nets = net_indices.len();
                if total_nets < 2 {
                    continue;
                }
                total_net_ties += 1;
                truncated |= total_nets > MAX_TIE_NETS;
                let mut sorted_nets = BTreeSet::new();
                for net_idx in net_indices {
                    let (resolved_name, net) = names_for(graph, net_idx);
                    sorted_nets.insert((net.to_owned(), resolved_name.to_owned()));
                    if sorted_nets.len() > MAX_TIE_NETS {
                        sorted_nets.pop_last();
                    }
                }
                let nets = sorted_nets.into_iter().map(|(net, resolved_name)| TiedNet { net, resolved_name }).collect();
                let locations = symbol_locations.get_or_insert_with(|| {
                    let mut map = BTreeMap::new();
                    for (si, sheet) in project.sheets.iter().enumerate() {
                        for (i, symbol) in sheet.symbols.iter().enumerate() {
                            map.insert(symbol.ordinal, (si, i));
                        }
                    }
                    map
                });
                let mut bounded = Vec::new();
                let mut total_appearances = 0usize;
                for (_, &symbol_ordinal) in project.units.range((component, String::new())..).take_while(|((owner, _), _)| *owner == component) {
                    let Some(&(sheet_idx, symbol_idx)) = locations.get(&symbol_ordinal) else { continue };
                    let Some(sheet) = project.sheets.get(sheet_idx) else { continue };
                    let Some(symbol) = sheet.symbols.get(symbol_idx) else { continue };
                    total_appearances += 1;
                    let appearance =
                        Appearance { sheet: SheetTarget { project: project.id(), sheet: sheet.sheet_id }, symbol: symbol.id(), at: symbol.position };
                    push_bounded_appearance(&mut bounded, (sheet.sheet_id, symbol_ordinal, appearance));
                }
                let appearance_clipped = total_appearances > bounded.len();
                tie_appearances_truncated |= appearance_clipped;
                truncated |= appearance_clipped;
                let appearances = bounded.into_iter().map(|(_, _, appearance)| appearance).collect();
                net_ties.push(NetTie {
                    part: part.id(),
                    reference: part.reference().to_owned(),
                    group: group.id.clone(),
                    nets,
                    total_nets,
                    appearances,
                });
            }
        }
    }
    Report { findings, total_findings, net_ties, total_net_ties, truncated, tie_appearances_truncated }
}

/// Borrow the resolved and qualified names exactly as published by connectivity.
fn names_for(graph: &Connectivity, index: usize) -> (&str, &str) {
    let resolved = graph.net_names(index).first().map_or("", String::as_str);
    let net = graph.display_names.get(index).and_then(Option::as_deref).unwrap_or(resolved);
    (resolved, net)
}

/// Insert one placement in fixed order (source, sheet, y, x, object), keeping at most `MAX_PLACEMENTS`.
pub(super) fn push_bounded_placement<'a>(placements: &mut Vec<&'a Placement>, placement: &'a Placement) {
    let pos = placements.partition_point(|other| placement_key(other) <= placement_key(placement));
    if pos < MAX_PLACEMENTS {
        if placements.len() == MAX_PLACEMENTS {
            placements.pop();
        }
        placements.insert(pos, placement);
    }
}

/// Preserve placement order when keeping only the first few details.
pub(super) fn placement_key(at: &Placement) -> (Source, uuid::Uuid, i64, i64, &str) {
    (at.source, at.sheet.id(), at.at.y_nm, at.at.x_nm, &at.object)
}

/// Insert one symbol appearance in fixed order `(sheet, symbol_ordinal)`, keeping at most
/// `MAX_TIE_APPEARANCES`.
pub(super) fn push_bounded_appearance(appearances: &mut Vec<(uuid::Uuid, u64, Appearance)>, item: (uuid::Uuid, u64, Appearance)) {
    let key = (item.0, item.1);
    let pos = appearances.partition_point(|other| (other.0, other.1) <= key);
    if pos < MAX_TIE_APPEARANCES {
        if appearances.len() == MAX_TIE_APPEARANCES {
            appearances.pop();
        }
        appearances.insert(pos, item);
    }
}

impl Project {
    /// Report nets that carry more than one authored name, over the whole project. The
    /// display name connectivity resolved is reported with each finding and left unchanged.
    pub fn check_net_names(&self) -> Report {
        evaluate(self)
    }
}

#[cfg(test)]
mod tests;
