//! Differential-pair electrical rules check over explicit net-registry pair records.
//!
//! Pairs come strictly from `Project::net_registry.pairs` (stored positive and negative net
//! identities), never from net-name suffixes. This rule reports declared pairs with a missing
//! member net and live nets shared across multiple declared pairs.

use super::waivers::{self, Screen};
use crate::{
    Project,
    nets::{PairMemberResolver, PairMemberStatus, Retirement, State},
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use uuid::Uuid;

/// Bound detailed finding records independently of pair count, matching no-connect ERC.
pub const MAX_FINDINGS: usize = 256;

/// Which member of a declared differential pair is involved in a finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberPolarity {
    Positive,
    Negative,
}

impl MemberPolarity {
    /// Canonical wire and report token for this differential-pair side.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Positive => "positive",
            Self::Negative => "negative",
        }
    }
}

/// Why a member net identity has no current authoritative network in the schematic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    /// The net was removed from the schematic and retired.
    RetiredRemoved,
    /// The net was merged into another network and retired.
    RetiredMerged,
    /// The net was retired by explicit ambiguity resolution.
    RetiredResolution,
    /// The net split without a unique continuation and awaits resolution.
    Ambiguous,
    /// The net identity is absent or does not resolve to a current meaningful network.
    Missing,
}

/// Stable identity of the declared pair and member involved in a finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    pub pair: Uuid,
    pub pair_name: String,
    pub missing_polarity: MemberPolarity,
    pub missing_net: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present_net: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present_net_name: Option<String>,
}

/// One differential-pair finding. Keys use rule and pair identity, never report ordering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub key: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub message: String,
    pub target: Target,
    pub member_state: MemberState,
}

/// One pair's use of a net that more than one pair uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairMembership {
    pub pair: Uuid,
    pub pair_name: String,
    pub polarity: MemberPolarity,
    /// The member identity the pair stores; differs from the shared net after a merge.
    pub member: Uuid,
}

/// One net used by two or more differential pairs. The key is `net_in_multiple_pairs/<net>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SharedNetFinding {
    pub key: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub message: String,
    pub net: Uuid,
    pub net_name: String,
    /// Every pair using the net, in pair-ID then polarity order.
    pub pairs: Vec<PairMembership>,
}

/// The rule id of [`SharedNetFinding`].
pub const NET_IN_MULTIPLE_PAIRS: &str = "net_in_multiple_pairs";

/// Snapshot-qualified differential-pair ERC report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub project: Uuid,
    pub revision: u64,
    pub total_pairs: usize,
    pub findings: Vec<Finding>,
    pub shared_net_findings: Vec<SharedNetFinding>,
    pub total_findings: usize,
    pub truncated: bool,
}

impl Report {
    /// Total detailed records retained across all differential-pair finding kinds.
    fn retained(&self) -> usize {
        self.findings.len() + self.shared_net_findings.len()
    }

    /// Count every finding while retaining a bounded detailed prefix for UI and MCP consumers.
    fn push(&mut self, finding: Finding) {
        self.total_findings += 1;
        if self.retained() < MAX_FINDINGS {
            self.findings.push(finding);
        }
        self.truncated = self.total_findings > self.retained();
    }
}

/// Map a non-active member resolution to its reported missing-member state.
fn missing_state(status: PairMemberStatus) -> Option<MemberState> {
    match status {
        PairMemberStatus::Active { .. } => None,
        PairMemberStatus::RetiredRemoved => Some(MemberState::RetiredRemoved),
        PairMemberStatus::RetiredMerged => Some(MemberState::RetiredMerged),
        PairMemberStatus::RetiredResolution => Some(MemberState::RetiredResolution),
        PairMemberStatus::Ambiguous => Some(MemberState::Ambiguous),
        PairMemberStatus::Missing => Some(MemberState::Missing),
    }
}

/// One resumable unique-successor continuation walk and cache backfill for a retired pair member.
struct ContinuationWalk {
    polarity: MemberPolarity,
    member: Uuid,
    current: Uuid,
    path: Vec<Uuid>,
    target: Option<Option<Uuid>>,
}

impl ContinuationWalk {
    fn new(polarity: MemberPolarity, member: Uuid) -> Self {
        Self { polarity, member, current: member, path: Vec::new(), target: None }
    }

    fn resolved(polarity: MemberPolarity, member: Uuid) -> Self {
        Self { polarity, member, current: member, path: Vec::new(), target: Some(Some(member)) }
    }
}

/// Resumable, bounded-batch differential-pair ERC evaluator over one immutable snapshot.
/// Shared by synchronous [`screen`] and incremental/off-thread [`super::CheckJob`].
pub(super) struct CheckState {
    order: Option<Vec<usize>>,
    cursor: usize,
    resolver: PairMemberResolver,
    continuations: VecDeque<ContinuationWalk>,
    /// Memoized merge/resolution continuation targets so converging chains are walked once.
    current_net_cache: BTreeMap<Uuid, Option<Uuid>>,
    /// Memberships grouped by resolved current net in canonical `(pair.id, polarity)` order.
    shared_users: BTreeMap<Uuid, Vec<PairMembership>>,
    report: Report,
}

impl CheckState {
    /// Prepare incremental evaluation without scanning or sorting already-canonical pair lists.
    pub(super) fn new(project: &Project, revision: u64) -> Self {
        let pairs = &project.net_registry.pairs;
        let already_sorted = pairs.windows(2).all(|window| window[0].id <= window[1].id);
        let order = (!already_sorted).then(|| {
            let mut indices: Vec<usize> = (0..pairs.len()).collect();
            indices.sort_by_key(|&index| pairs[index].id);
            indices
        });
        Self {
            order,
            cursor: 0,
            resolver: PairMemberResolver::new(),
            continuations: VecDeque::new(),
            current_net_cache: BTreeMap::new(),
            shared_users: BTreeMap::new(),
            report: Report {
                project: project.id(),
                revision,
                total_pairs: pairs.len(),
                findings: Vec::new(),
                shared_net_findings: Vec::new(),
                total_findings: 0,
                truncated: false,
            },
        }
    }

    /// Advance bounded anchor-graph construction by at most `budget` steps; returns `true` when ready.
    pub(super) fn step_graph(&mut self, project: &Project, budget: usize) -> bool {
        self.resolver.step_graph(project, budget)
    }

    /// Charge each pair, continuation hop, cache write or shared-net candidate to the budget.
    pub(super) fn step(&mut self, project: &Project, budget: usize, screen: &mut Screen) -> bool {
        let pairs = &project.net_registry.pairs;
        for _ in 0..budget.max(1) {
            if self.cursor == pairs.len() {
                if self.step_shared(project, screen) {
                    return true;
                }
                continue;
            }
            let index = self.order.as_ref().map_or(self.cursor, |indices| indices[self.cursor]);
            if let Some(mut walk) = self.continuations.pop_front() {
                if !self.step_continuation(project, &pairs[index], &mut walk) {
                    self.continuations.push_front(walk);
                } else if self.continuations.is_empty() {
                    self.cursor += 1;
                }
                continue;
            }
            let pair = &pairs[index];
            let positive = self.resolver.resolve(project, pair.positive);
            let negative = self.resolver.resolve(project, pair.negative);
            if let Some(member_state) = missing_state(positive) {
                self.record_finding(project, pair, MemberPolarity::Positive, pair.positive, pair.negative, negative, member_state, screen);
            }
            if let Some(member_state) = missing_state(negative) {
                self.record_finding(project, pair, MemberPolarity::Negative, pair.negative, pair.positive, positive, member_state, screen);
            }
            for (side, net, status) in [(MemberPolarity::Positive, pair.positive, positive), (MemberPolarity::Negative, pair.negative, negative)] {
                if pairs.len() >= 2 {
                    match status {
                        PairMemberStatus::Active { .. } if self.continuations.is_empty() => {
                            self.record_shared_user(pair, side, net, net);
                        }
                        PairMemberStatus::Active { .. } => {
                            self.continuations.push_back(ContinuationWalk::resolved(side, net));
                        }
                        PairMemberStatus::RetiredMerged | PairMemberStatus::RetiredResolution => {
                            self.continuations.push_back(ContinuationWalk::new(side, net));
                        }
                        PairMemberStatus::RetiredRemoved | PairMemberStatus::Ambiguous | PairMemberStatus::Missing => {}
                    }
                }
            }
            if self.continuations.is_empty() {
                self.cursor += 1;
            }
        }
        false
    }

    /// Consume one candidate net after ordinary member findings have claimed their detail slots.
    fn step_shared(&mut self, project: &Project, screen: &mut Screen) -> bool {
        let Some((net, memberships)) = self.shared_users.pop_first() else { return true };
        if memberships.first().zip(memberships.last()).is_some_and(|(a, b)| a.pair != b.pair)
            && let PairMemberStatus::Active { network, generated_number } = self.resolver.resolve(project, net)
        {
            if !screen.watches() && self.report.retained() >= MAX_FINDINGS {
                self.report.total_findings += 1;
                self.report.truncated = true;
                return self.shared_users.is_empty();
            }
            let name = self.resolver.active_name(project, network, generated_number);
            let finding = shared_finding(net, &name, memberships);
            if screen.watches() {
                let circuit = || {
                    let mut parts = Vec::with_capacity(2 + finding.pairs.len() * 4);
                    parts.push(finding.net.to_string());
                    parts.push(finding.net_name.clone());
                    for membership in &finding.pairs {
                        parts.push(membership.pair.to_string());
                        parts.push(membership.pair_name.clone());
                        parts.push(membership.polarity.as_str().to_owned());
                        parts.push(membership.member.to_string());
                    }
                    parts
                };
                if screen.covers(&finding.key, None, circuit, || waivers::Finding::DifferentialPairSharedNet(finding.clone())) {
                    return self.shared_users.is_empty();
                }
            }
            self.report.total_findings += 1;
            if self.report.retained() < MAX_FINDINGS {
                self.report.shared_net_findings.push(finding);
            }
            self.report.truncated = self.report.total_findings > self.report.retained();
        }
        self.shared_users.is_empty()
    }

    /// Record one pair member under its resolved current net in canonical `(pair.id, polarity)` order.
    fn record_shared_user(&mut self, pair: &crate::nets::Pair, polarity: MemberPolarity, member: Uuid, current: Uuid) {
        self.shared_users.entry(current).or_default().push(PairMembership { pair: pair.id, pair_name: pair.name.clone(), polarity, member });
    }

    /// Advance one unique-successor continuation hop or one cache backfill update for a retired
    /// pair member; returns `true` when this walk has finished and recorded any live target.
    fn step_continuation(&mut self, project: &Project, pair: &crate::nets::Pair, walk: &mut ContinuationWalk) -> bool {
        if let Some(target) = walk.target {
            if let Some(visited) = walk.path.pop() {
                self.current_net_cache.insert(visited, target);
                return false;
            }
            if let Some(net) = target {
                self.record_shared_user(pair, walk.polarity, walk.member, net);
            }
            return true;
        }
        if let Some(&target) = self.current_net_cache.get(&walk.current) {
            walk.target = Some(target);
            if walk.path.is_empty() {
                if let Some(net) = target {
                    self.record_shared_user(pair, walk.polarity, walk.member, net);
                }
                return true;
            }
            return false;
        }
        // Mark an unfinished identity unresolved to also stop cycles.
        self.current_net_cache.insert(walk.current, None);
        walk.path.push(walk.current);
        match project.net_registry.canonical_record(walk.current).map(|record| &record.state) {
            Some(State::Active {}) => walk.target = Some(Some(walk.current)),
            Some(State::Retired { reason: Retirement::Merged | Retirement::Resolution, successors, .. }) if successors.len() == 1 => {
                walk.current = successors[0];
            }
            _ => walk.target = Some(None),
        }
        false
    }

    /// Count every finding accurately while avoiding string/name formatting beyond `MAX_FINDINGS`.
    #[allow(clippy::too_many_arguments)]
    fn record_finding(
        &mut self,
        project: &Project,
        pair: &crate::nets::Pair,
        missing_polarity: MemberPolarity,
        missing_net: Uuid,
        other_net: Uuid,
        other_status: PairMemberStatus,
        member_state: MemberState,
        screen: &mut Screen,
    ) {
        if !screen.watches() && self.report.retained() >= MAX_FINDINGS {
            self.report.total_findings += 1;
            self.report.truncated = true;
            return;
        }
        let (rule, missing_label, other_label) = match missing_polarity {
            MemberPolarity::Positive => ("missing_positive_net", "positive", "negative"),
            MemberPolarity::Negative => ("missing_negative_net", "negative", "positive"),
        };
        let key = format!("{rule}/{}", pair.id);
        let state_label = match member_state {
            MemberState::RetiredRemoved => "retired_removed",
            MemberState::RetiredMerged => "retired_merged",
            MemberState::RetiredResolution => "retired_resolution",
            MemberState::Ambiguous => "ambiguous",
            MemberState::Missing => "missing",
        };
        let present = |resolver: &mut PairMemberResolver| match other_status {
            PairMemberStatus::Active { network, generated_number } => {
                (Some(other_net), Some(resolver.active_name(project, network, generated_number)))
            }
            _ => (None, None),
        };
        let build = |key: String, (present_net, present_net_name): (Option<Uuid>, Option<String>)| {
            let message = match &present_net_name {
                Some(name) => format!("Missing {missing_label} net for differential pair {} ({other_label} net {name}).", pair.name),
                None => format!("Missing {missing_label} net for differential pair {}.", pair.name),
            };
            Finding {
                key,
                rule,
                severity: "error",
                message,
                target: Target { pair: pair.id, pair_name: pair.name.clone(), missing_polarity, missing_net, present_net, present_net_name },
                member_state,
            }
        };
        if screen.watches() {
            let (present_net, present_net_name) = present(&mut self.resolver);
            let circuit = || {
                vec![
                    pair.id.to_string(),
                    missing_label.to_owned(),
                    missing_net.to_string(),
                    state_label.to_owned(),
                    present_net.map(|id| id.to_string()).unwrap_or_default(),
                    present_net_name.clone().unwrap_or_default(),
                ]
            };
            if screen.covers(&key, None, circuit, || waivers::Finding::DifferentialPair(build(key.clone(), (present_net, present_net_name.clone()))))
            {
                return;
            }
            if self.report.retained() >= MAX_FINDINGS {
                self.report.total_findings += 1;
                self.report.truncated = true;
                return;
            }
            self.report.push(build(key, (present_net, present_net_name)));
            return;
        }
        let present_val = present(&mut self.resolver);
        self.report.push(build(key, present_val));
    }

    /// Checked pairs and total declared pairs for incremental progress reporting.
    pub(super) fn progress(&self) -> (usize, usize) {
        (self.cursor, self.report.total_pairs)
    }

    /// Consume the completed evaluation state and return the final report.
    pub(super) fn into_report(self) -> Report {
        self.report
    }
}

/// Check every declared differential pair in canonical pair-ID order for missing members and shared nets,
/// leaving out the findings `screen` covers.
/// Read-only: never mutates the project, promotes nets, or infers pairs from net-name suffixes.
pub(crate) fn screen(project: &Project, revision: u64, screen: &mut Screen) -> Report {
    let mut state = CheckState::new(project, revision);
    while !state.step(project, 1024, screen) {}
    state.into_report()
}

/// Build the shared error for a resolved net and its ordered memberships.
fn shared_finding(net: Uuid, name: &str, pairs: Vec<PairMembership>) -> SharedNetFinding {
    let uses = pairs.iter().map(|membership| format!("{} ({})", membership.pair_name, membership.polarity.as_str())).collect::<Vec<_>>();
    let listed = match uses.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => uses.join(""),
    };
    SharedNetFinding {
        key: format!("{NET_IN_MULTIPLE_PAIRS}/{net}"),
        rule: NET_IN_MULTIPLE_PAIRS,
        severity: "error",
        message: format!("Net {name} belongs to more than one differential pair: {listed}."),
        net,
        net_name: name.to_owned(),
        pairs,
    }
}
