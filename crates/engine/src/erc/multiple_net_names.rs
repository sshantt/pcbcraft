//! Nets that carry more than one authored name (`multiple_net_names`).
//!
//! Power symbols, global labels and local labels give a net its name. When anchors with different
//! names end up on one resolved net, every name but one is lost in the netlist, so the check reports
//! the net once with all the names involved and the anchors that bring them.
//!
//! Power symbols and global labels name the net project-wide, so two different global names on one
//! resolved net always conflict, whichever sheet or shared pin of a multi-unit part joins them. A
//! local label names the net only on its own sheet: it conflicts with the other names that its own
//! sheet's wiring connects to it, but not with a name another sheet gives the net through a
//! hierarchical connection. Hierarchical labels and sheet pins are interfaces between sheets, not
//! names of the net, so they never take part.
//!
//! A finding is an error when two different power symbol names meet, such as +3V3 and +5V, and a
//! warning otherwise. Declared footprint net ties (`FootprintDefinition.net_ties`) that join two
//! or more distinct schematic nets are reported separately as informational accepted ties without
//! counting as findings or suppressing conflicts. The check is read-only.

use super::waivers::{self, Screen};
use crate::{
    Project, SheetTarget,
    no_connect::Appearance,
    schematic::{Connectivity, Point, WireEndpoint, symbol_id},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Stable machine rule identity for the multiple-net-names check.
pub const RULE_ID: &str = "multiple_net_names";
/// Stable machine name for the primary alias selection rule among authored names.
///
/// Display naming applies project-wide qualification (`<path>::<primary>`, and `~<digest>` when
/// equal paths also collide) after this rule picks the primary alias.
pub const RESOLUTION_RULE: &str = "bytewise_smallest_name";
/// Maximum number of detailed findings kept in one report; totals remain exact.
pub const MAX_FINDINGS: usize = 256;
/// Maximum number of anchors listed per finding, bounding report size on heavily named nets.
pub const MAX_ANCHORS_PER_FINDING: usize = 64;
/// Maximum number of accepted net ties kept in one report; `total_net_ties` remains exact.
pub const MAX_NET_TIES: usize = 256;
/// Maximum number of distinct joined schematic nets listed per accepted net tie.
pub const MAX_TIE_NETS: usize = 64;
/// Maximum number of placed symbol appearances listed per accepted net tie.
pub const MAX_TIE_APPEARANCES: usize = 16;

/// What kind of authored anchor gives a net one of its names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorKind {
    /// A power symbol, named by its value. Its name is project-wide.
    Power,
    /// A global label. Its name is project-wide.
    GlobalLabel,
    /// A local label. Its name only connects on its own sheet.
    LocalLabel,
}

impl AnchorKind {
    /// Whether the name connects on every sheet rather than only on its own.
    const fn global(self) -> bool {
        !matches!(self, Self::LocalLabel)
    }
}

/// One anchor that gives the net a name, with the place to show it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Anchor {
    pub kind: AnchorKind,
    /// The name as it connects, after project variables are resolved.
    pub name: String,
    pub sheet: SheetTarget,
    /// The power symbol (`symbol-N`) or the label (`net-label-N`) that carries the name.
    pub object: String,
    pub at: Point,
}

/// One finding per resolved net that carries more than one name.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub key: String,
    pub rule: &'static str,
    /// `error` when two power symbol names meet, otherwise `warning`.
    pub severity: &'static str,
    pub net_id: Option<uuid::Uuid>,
    /// The resolved display name the netlist uses for this net: the primary alias chosen by
    /// [`Self::resolution`], qualified with `<path>::<primary>` (and `~<digest>` if equal paths
    /// also collide) when another net in the project shares that primary name.
    pub net_name: String,
    /// Machine name of the primary alias selection rule (UTF-8 bytewise smallest authored name),
    /// applied before any project-wide display qualification on [`Self::net_name`].
    pub resolution: &'static str,
    /// The conflicting names, sorted.
    pub names: Vec<String>,
    /// The power symbol names among them, sorted.
    pub power_names: Vec<String>,
    /// The anchors that bring the conflicting names, by name, sheet and object.
    pub anchors: Vec<Anchor>,
    pub total_anchors: usize,
    pub anchors_truncated: bool,
    /// Every power, global and local name on the net, sorted, including names that do not
    /// conflict. The waiver fingerprint uses these, so a waiver goes stale when any name joins
    /// or leaves the net. Hierarchical interface names are not included.
    #[serde(skip)]
    pub(crate) all_names: Vec<String>,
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

/// Snapshot-qualified multiple-net-names report with exact totals and bounded detail lists.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub project: uuid::Uuid,
    pub revision: u64,
    pub findings: Vec<Finding>,
    pub total_findings: usize,
    pub total_errors: usize,
    /// Informational accepted declared footprint net ties joining two or more distinct schematic nets.
    pub net_ties: Vec<NetTie>,
    /// Exact count of accepted declared net ties, including any omitted beyond `MAX_NET_TIES`.
    pub total_net_ties: usize,
    pub truncated: bool,
    /// Whether any retained net tie omitted symbol appearances beyond `MAX_TIE_APPEARANCES`.
    /// Omitted from JSON because `truncated` already summarizes all omissions on the wire.
    #[serde(skip)]
    pub tie_appearances_truncated: bool,
}

impl Report {
    /// Whether any accepted net tie, tied net or symbol appearance was omitted.
    pub fn net_ties_truncated(&self) -> bool {
        self.tie_appearances_truncated
            || self.net_ties.len() < self.total_net_ties
            || self.net_ties.iter().any(|tie| tie.nets.len() < tie.total_nets)
    }
}

/// An anchor on a candidate net, with what orders it and the sheet-local group it names.
struct Placed {
    anchor: Anchor,
    /// The sheet's position in project order.
    sheet: usize,
    /// The symbol ordinal or label ID behind [`Anchor::object`], which orders anchors by number.
    ordinal: u64,
    /// The anchor's group in its own sheet's wiring alone, if it has one.
    local_group: Option<usize>,
}

/// Fast check whether any pinned footprint definition in the project declares net ties.
fn has_any_net_tie_definition(project: &Project) -> bool {
    project.schematic_packages.definitions.values().any(|def| !def.net_ties.is_empty())
        || project.board.definitions.values().any(|def| !def.net_ties.is_empty())
}

/// Evaluate the multiple-net-names rule over hierarchy-resolved connectivity without editing the project.
pub fn check(project: &Project, revision: u64) -> Report {
    screen(project, revision, &mut Screen::default())
}

/// The same check, leaving out the findings `screen` covers.
pub(crate) fn screen(project: &Project, revision: u64, screen: &mut Screen) -> Report {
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
    let graph = project.borrowed_electrical_connectivity();
    // Only a net that already resolves to more than one name can conflict.
    let candidates: BTreeSet<usize> = (0..graph.nets.len()).filter(|&net| graph.net_names(net).len() > 1).collect();
    if candidates.is_empty() && tie_assignments.is_empty() {
        return Report {
            project: project.id(),
            revision,
            findings: Vec::new(),
            total_findings: 0,
            total_errors: 0,
            net_ties: Vec::new(),
            total_net_ties: 0,
            truncated: false,
            tie_appearances_truncated: false,
        };
    }
    let (findings, total_findings, total_errors) = if candidates.is_empty() {
        (Vec::new(), 0, 0)
    } else {
        let by_net = anchors(project, graph, &candidates);
        let net_ids = project.persistent_net_ids().unwrap_or_default();
        let mut findings: Vec<Finding> = by_net
            .into_iter()
            .filter_map(|(net, placed)| conflict(graph, net, net_ids.get(net).copied().flatten(), placed))
            .collect();
        findings.sort_by(report_order);
        findings.retain(|finding| {
            let circuit = || waivers::counted(&finding.all_names, finding.power_names.clone());
            !screen.covers(&finding.key, None, circuit, || waivers::Finding::MultipleNetNames(finding.clone()))
        });
        let total_findings = findings.len();
        let total_errors = findings.iter().filter(|finding| finding.severity == "error").count();
        findings.truncate(MAX_FINDINGS);
        (findings, total_findings, total_errors)
    };
    let (net_ties, total_net_ties, ties_truncated, tie_appearances_truncated) =
        if tie_assignments.is_empty() { (Vec::new(), 0, false, false) } else { collect_net_ties(project, graph, tie_assignments) };
    Report {
        project: project.id(),
        revision,
        findings,
        total_findings,
        total_errors,
        net_ties,
        total_net_ties,
        truncated: total_findings > MAX_FINDINGS || ties_truncated,
        tie_appearances_truncated,
    }
}

/// Resolve and collect accepted declared footprint net ties joining two or more distinct nets.
fn collect_net_ties(
    project: &Project,
    graph: &Connectivity,
    tie_assignments: Vec<(u64, crate::board::assignment::Assignment)>,
) -> (Vec<NetTie>, usize, bool, bool) {
    let mut net_ties = Vec::new();
    let mut total_net_ties = 0;
    let mut truncated = false;
    let mut tie_appearances_truncated = false;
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
            net_ties.push(NetTie { part: part.id(), reference: part.reference().to_owned(), group: group.id.clone(), nets, total_nets, appearances });
        }
    }
    (net_ties, total_net_ties, truncated, tie_appearances_truncated)
}

/// Borrow the resolved and qualified names exactly as published by connectivity.
fn names_for(graph: &Connectivity, index: usize) -> (&str, &str) {
    let resolved = graph.net_names(index).first().map_or("", String::as_str);
    let net = graph.borrowed_net_name(index).unwrap_or(resolved);
    (resolved, net)
}

/// Insert one symbol appearance in fixed order `(sheet, symbol_ordinal)`, keeping at most
/// `MAX_TIE_APPEARANCES`.
fn push_bounded_appearance(appearances: &mut Vec<(uuid::Uuid, u64, Appearance)>, item: (uuid::Uuid, u64, Appearance)) {
    let key = (item.0, item.1);
    let pos = appearances.partition_point(|other| (other.0, other.1) <= key);
    if pos < MAX_TIE_APPEARANCES {
        if appearances.len() == MAX_TIE_APPEARANCES {
            appearances.pop();
        }
        appearances.insert(pos, item);
    }
}

/// The report order: errors first, so the bounded detail list keeps them, then by names and key.
fn report_order(a: &Finding, b: &Finding) -> std::cmp::Ordering {
    (a.severity != "error", &a.names, &a.key).cmp(&(b.severity != "error", &b.names, &b.key))
}

/// Every power symbol, global label and local label on a candidate net, grouped by net. Hierarchical
/// labels are left out. A sheet's own wiring is only resolved when one of its anchors is on a
/// candidate net.
fn anchors(project: &Project, graph: &Connectivity, candidates: &BTreeSet<usize>) -> BTreeMap<usize, Vec<Placed>> {
    let mut by_net: BTreeMap<usize, Vec<Placed>> = BTreeMap::new();
    for (sheet_index, info) in project.sheets().enumerate() {
        let Some(view) = project.for_sheet(info.target) else { continue };
        let mut local: Option<Connectivity> = None;
        for (end, name, at, global) in view.wire_markers() {
            let (kind, ordinal, object) = match end {
                WireEndpoint::Terminal(terminal) => (AnchorKind::Power, terminal.symbol, symbol_id(terminal.symbol)),
                WireEndpoint::NetLabel(id) if global => (AnchorKind::GlobalLabel, id, format!("net-label-{id}")),
                WireEndpoint::NetLabel(id) => (AnchorKind::LocalLabel, id, format!("net-label-{id}")),
                _ => continue,
            };
            let Some(net) = graph.overview_net_index(end).filter(|net| candidates.contains(net)) else { continue };
            let local_group = local.get_or_insert_with(|| view.sheet_local_named_connectivity()).overview_net_index(end);
            let anchor = Anchor { kind, name: view.resolved_net_name(name).into_owned(), sheet: info.target, object, at };
            by_net.entry(net).or_default().push(Placed { anchor, sheet: sheet_index, ordinal, local_group });
        }
    }
    by_net
}

/// The finding for one net, or `None` when its names do not conflict. Different global names
/// always conflict; names otherwise conflict only within one sheet-local group.
fn conflict(graph: &Connectivity, net: usize, net_id: Option<uuid::Uuid>, mut placed: Vec<Placed>) -> Option<Finding> {
    let all_names: Vec<String> = placed.iter().map(|item| item.anchor.name.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let globals: BTreeSet<&str> = placed.iter().filter(|item| item.anchor.kind.global()).map(|item| item.anchor.name.as_str()).collect();
    let mut involved = vec![false; placed.len()];
    if globals.len() > 1 {
        for (flag, item) in involved.iter_mut().zip(&placed) {
            *flag |= item.anchor.kind.global();
        }
    }
    let mut scopes: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
    for (index, item) in placed.iter().enumerate() {
        if let Some(group) = item.local_group {
            scopes.entry((item.sheet, group)).or_default().push(index);
        }
    }
    for members in scopes.values() {
        let names: BTreeSet<&str> = members.iter().map(|&index| placed[index].anchor.name.as_str()).collect();
        if names.len() > 1 {
            for &index in members {
                involved[index] = true;
            }
        }
    }
    let mut kept = involved.into_iter();
    placed.retain(|_| kept.next().unwrap_or(false));
    if placed.is_empty() {
        return None;
    }
    placed.sort_by(|a, b| (&a.anchor.name, a.sheet, a.anchor.kind, a.ordinal).cmp(&(&b.anchor.name, b.sheet, b.anchor.kind, b.ordinal)));
    let names: Vec<String> = placed.iter().map(|item| item.anchor.name.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let power_names: Vec<String> = placed
        .iter()
        .filter(|item| item.anchor.kind == AnchorKind::Power)
        .map(|item| item.anchor.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let key = match net_id {
        Some(id) => format!("{RULE_ID}/net/{id}"),
        // Without a persistent net, the oldest anchor of the first sheet stands for the net, so a
        // name added later keeps the key and only changes the circuit.
        None => {
            let first = placed.iter().min_by_key(|item| (item.sheet, item.anchor.kind, item.ordinal))?;
            format!("{RULE_ID}/{}/{}", first.anchor.sheet.id(), first.anchor.object)
        }
    };
    let total_anchors = placed.len();
    let anchors = placed.into_iter().take(MAX_ANCHORS_PER_FINDING).map(|item| item.anchor).collect();
    Some(Finding {
        key,
        rule: RULE_ID,
        severity: if power_names.len() > 1 { "error" } else { "warning" },
        net_id,
        net_name: graph.net_name(net),
        resolution: RESOLUTION_RULE,
        names,
        power_names,
        anchors,
        total_anchors,
        anchors_truncated: total_anchors > MAX_ANCHORS_PER_FINDING,
        all_names,
    })
}

impl Project {
    /// Evaluate the multiple-net-names ERC rule on this snapshot without modifying project state.
    pub fn check_multiple_net_names(&self, revision: u64) -> Report {
        check(self, revision)
    }
}

#[cfg(test)]
mod tests;
