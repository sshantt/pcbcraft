//! Power and ground net checks.
//!
//! Supply identity comes only from the electrical role each library definition declares (respecting
//! any selected alternate pin function): a `power_in` pin consumes a supply, a `power_out` pin
//! provides one, and an ordinary power symbol (a definition with an explicit power behavior, named
//! by its component's Value) labels the global rail without supplying it. Symbol drawings and
//! display names are never read.
//!
//! The first check is `power_input_not_driven`: a connected net that carries at least one
//! `power_in` pin but no `power_out` pin (or explicit external-supply marker, once declared) gets
//! one warning naming the rail, listing its `power_in` pins for navigation, and explaining that
//! an externally powered rail can be cleared with an explicit external-supply marker. A power
//! symbol's own terminal is excluded from consumers so a bare power symbol on a passive net does
//! not self-flag, and does not mark the net supplied. Pins that are on no wired or named net
//! (including bare version-7 stacked pins) are left to the no-connect rule.
//!
//! Each net is aggregated once, deduplicating logical terminals drawn on several units of one
//! part, so the work grows with the number of placed pins, not with pin pairs.

use crate::Project;
use crate::no_connect::Appearance;
use serde::Serialize;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Stable rule identity in the shared ERC registry.
pub const RULE_ID: &str = "power_nets";
/// Maximum number of detailed findings retained in one report.
pub const MAX_FINDINGS: usize = 256;
/// Maximum number of pins retained in one finding's `members` list.
pub const MAX_FINDING_MEMBERS: usize = 64;

/// What a power-net finding reports. Later power checks add kinds here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A net with `power_in` pins and nothing that supplies it.
    PowerInputNotDriven,
}

impl Kind {
    /// Stable machine name used in finding keys.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerInputNotDriven => "power_input_not_driven",
        }
    }
}

/// How serious a power-net finding is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// An electrical mistake: the design will not work as drawn.
    Error,
    /// Something to review.
    Warning,
}

/// One logical component pin named by a finding, with every place it is drawn.
#[derive(Clone, Debug, Serialize)]
pub struct Member {
    pub part: String,
    pub reference: String,
    pub terminal: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub appearances: Vec<Appearance>,
}

/// One power-net finding on one electrical net.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    /// Stable key from the rule, the kind and the net's persistent identity (or, without one,
    /// its first logical pin); never from report order.
    pub key: String,
    pub rule: &'static str,
    pub kind: Kind,
    pub severity: Severity,
    /// Persistent net UUID when the net registry assigns one; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_id: Option<Uuid>,
    /// Net display name, as the Net Inspector and netlist show it.
    pub net: String,
    /// Human-readable explanation naming the rail and how to resolve the finding.
    pub message: String,
    /// Exact number of pins this finding names.
    pub total_members: usize,
    /// Whether `members` is a bounded prefix of those pins.
    pub members_truncated: bool,
    /// The pins this finding names, in logical pin order, capped at [`MAX_FINDING_MEMBERS`].
    pub members: Vec<Member>,
}

/// Bounded power-net report for one project snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub project: Uuid,
    pub revision: u64,
    /// Detailed findings, ordered by each net's first logical pin, capped at [`MAX_FINDINGS`].
    pub findings: Vec<Finding>,
    /// Exact total number of findings, including those beyond the detailed list.
    pub total_findings: usize,
    /// Exact number of error-severity findings.
    pub error_count: usize,
    /// Exact number of warning-severity findings.
    pub warning_count: usize,
    /// Number of nets that carry at least one `power_in` pin.
    pub nets_checked: usize,
    /// Whether `findings` omits counted findings, or any finding truncated its `members`.
    pub truncated: bool,
}

/// A logical terminal: the component's ordinal and the pin's index in its definition.
type PinKey = (u64, usize);

/// What one net carries, as far as the power checks need to know.
#[derive(Default)]
struct NetPower {
    /// Consuming `power_in` pins (power symbol terminals excluded), with their appearances.
    inputs: BTreeMap<PinKey, Vec<Appearance>>,
    /// Whether a `power_out` pin supplies the net.
    supplied: bool,
    /// The net's first logical pin of any kind, which anchors a key without a net identity.
    first: Option<PinKey>,
}

impl Project {
    /// Evaluate the power and ground net checks on every connected electrical net. Read-only:
    /// changes no project data, history or revision.
    pub fn check_power_nets(&self, revision: u64) -> Report {
        let electrical = self.borrowed_electrical_connectivity();
        let wired_nets = self.wired_net_indices(electrical);
        let net_ids = self.persistent_net_ids().unwrap_or_default();
        let mut nets: BTreeMap<usize, NetPower> = BTreeMap::new();

        for sheet in self.sheets() {
            let Some(view) = self.for_sheet(sheet.target) else {
                continue;
            };
            for symbol in view.symbols() {
                let Some(part) = self.components.get(&symbol.component) else {
                    continue;
                };
                let power_terminal = part.definition.power_terminal();
                for (terminal, at) in symbol.terminals().into_iter().zip(symbol.pins()) {
                    let Some(net_index) = electrical.net_index_for(terminal) else {
                        continue;
                    };
                    if !wired_nets.contains(&net_index) && electrical.net_names(net_index).is_empty() {
                        continue;
                    }
                    let Some(pin_index) = part.definition.pin_index(terminal.number()) else {
                        continue;
                    };
                    let Some(pin) = part.definition.pins().get(pin_index) else {
                        continue;
                    };
                    let key = (symbol.component, pin_index);
                    let net = nets.entry(net_index).or_default();
                    net.first = Some(net.first.map_or(key, |first| first.min(key)));
                    // Ordinary power symbols label a rail without supplying it; exclude the power
                    // symbol's own terminal from consumers so a passive net does not self-flag.
                    if power_terminal == Some(terminal.number()) {
                        continue;
                    }
                    let (_, electrical_type) = self.effective_pin(part, pin);
                    match electrical_type {
                        crate::schematic::ElectricalType::PowerOut => net.supplied = true,
                        crate::schematic::ElectricalType::PowerIn => {
                            net.inputs.entry(key).or_default().push(Appearance { sheet: sheet.target, symbol: symbol.id(), at });
                        }
                        _ => {}
                    }
                }
            }
        }

        let mut report = Report {
            project: self.id(),
            revision,
            findings: Vec::new(),
            total_findings: 0,
            error_count: 0,
            warning_count: 0,
            nets_checked: 0,
            truncated: false,
        };
        let mut ordered = nets.into_iter().filter(|(_, net)| !net.inputs.is_empty()).collect::<Vec<_>>();
        ordered.sort_by_key(|(_, net)| net.first);
        for (net_index, net) in ordered {
            report.nets_checked += 1;
            if net.supplied {
                continue;
            }
            report.total_findings += 1;
            report.warning_count += 1;
            if report.findings.len() >= MAX_FINDINGS {
                continue;
            }
            let net_id = net_ids.get(net_index).copied().flatten();
            let scope_key = match (net_id, net.first) {
                (Some(id), _) => format!("net/{id}"),
                (None, Some((component, pin_index))) => {
                    let terminal =
                        self.components.get(&component).and_then(|part| part.definition.pins().get(pin_index)).map_or("", |pin| pin.number.as_str());
                    format!("terminal/component-{component}/{terminal}")
                }
                (None, None) => format!("net-index/{net_index}"),
            };
            let total_members = net.inputs.len();
            let members = net
                .inputs
                .into_iter()
                .take(MAX_FINDING_MEMBERS)
                .filter_map(|((component, pin_index), appearances)| self.power_member(component, pin_index, appearances))
                .collect::<Vec<_>>();
            let kind = Kind::PowerInputNotDriven;
            let net_name = electrical.net_name(net_index);
            let message = format!(
                "Power rail {net_name} has power_in pins with no power_out source. Connect a power_out pin or add an explicit external-supply marker if it is powered externally."
            );
            report.findings.push(Finding {
                key: format!("{RULE_ID}/{}/{scope_key}", kind.as_str()),
                rule: RULE_ID,
                kind,
                severity: Severity::Warning,
                net_id,
                net: net_name,
                message,
                total_members,
                members_truncated: total_members > members.len(),
                members,
            });
        }
        report.truncated = report.total_findings > report.findings.len() || report.findings.iter().any(|finding| finding.members_truncated);
        report
    }

    /// Name one logical component pin and every place it is drawn, using its effective pin name.
    fn power_member(&self, component: u64, pin_index: usize, appearances: Vec<Appearance>) -> Option<Member> {
        let part = self.components.get(&component)?;
        let pin = part.definition.pins().get(pin_index)?;
        let (name, _) = self.effective_pin(part, pin);
        Some(Member { part: part.id(), reference: part.reference().to_owned(), terminal: pin.number.clone(), name: name.map(str::to_owned), appearances })
    }
}

#[cfg(test)]
mod tests;
