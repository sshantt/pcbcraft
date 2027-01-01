//! Selection resolves current logical identity without promoting nets or caching a second graph.
use super::{
    Anchor, AnchorKind, ClassTarget,
    graph::{Graph, GraphBuilder},
};
use crate::{CommandError, Project, SheetTarget, WireEndpoint};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

/// Snapshot-bound resolution of one board membership index to its current net authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedBoardMembership {
    Persistent(Uuid),
    Derived,
    Unassigned,
    Unavailable(String),
    InvalidParams(String),
}

/// Snapshot-bound cooperative authority for resolving authored copper and pad net memberships
/// without synchronously rebuilding the identity graph or accepted terminal index.
#[derive(Debug)]
pub(crate) struct BoardNetAuthority {
    pub(crate) terminal_nets: Option<Arc<crate::board::update::TerminalNets>>,
    pub(crate) intent: crate::board::via_nets::Memberships,
    targets: BTreeMap<usize, ResolvedBoardMembership>,
    graph_error: Option<String>,
}

impl BoardNetAuthority {
    /// Resolve one non-local board membership index in O(log M) using the prepared snapshot data.
    pub(crate) fn resolve(&self, membership: usize) -> ResolvedBoardMembership {
        if let Some(resolved) = self.targets.get(&membership) {
            return resolved.clone();
        }
        if let Some(error) = &self.graph_error {
            return ResolvedBoardMembership::InvalidParams(error.clone());
        }
        ResolvedBoardMembership::Unassigned
    }
}

/// Cooperatively build [`BoardNetAuthority`] for one immutable snapshot, yielding one unit per
/// baseline terminal, `GraphBuilder` step, registry record, anchor, membership and via.
pub(crate) async fn prepare_board_net_authority(project: &Project) -> Arc<BoardNetAuthority> {
    let terminal_nets = if let Some(baseline) = &project.board.baseline { Some(Arc::new(baseline.terminal_nets_async().await)) } else { None };

    let mut need_intent = !project.board.local_nets.is_empty();
    if !need_intent {
        for via in &project.board.vias {
            crate::board::work::yield_unit().await;
            #[cfg(test)]
            crate::board::work::EXPLAIN_SCAN_VISITS.with(|visits| visits.set(visits.get() + 1));
            if via.net_assignment.is_some() {
                need_intent = true;
                break;
            }
        }
    }
    let mut intent = crate::board::via_nets::Memberships::default();
    if need_intent {
        for (member, name) in project.board.local_nets.names() {
            crate::board::work::yield_unit().await;
            intent.names.insert(member, name);
        }
    }

    // Cooperatively warm `named_graph` before `GraphBuilder` runs so cold snapshots never
    // trigger a synchronous whole-project `build_named_graph` inside one poll.
    let electrical = project.prepare_named_graph_async().await;
    // A warm named graph can still have a cold label/port index. Its lazy fallback scans
    // every interface on the first nonterminal anchor, so populate it before that lookup.
    let mut index = crate::schematic::wiring::OverviewIndexBuilder::default();
    while !electrical.has_overview_index() {
        crate::board::work::yield_unit().await;
        electrical.step_overview_index(&mut index, 1);
    }

    let mut builder = GraphBuilder::default();
    let graph = loop {
        crate::board::work::yield_unit().await;
        match builder.step(project) {
            Ok(Some(graph)) => break Ok(graph),
            Ok(None) => {}
            Err(error) => break Err(error),
        }
    };

    let graph = match graph {
        Ok(graph) => graph,
        Err(error) => {
            return Arc::new(BoardNetAuthority { terminal_nets, intent, targets: BTreeMap::new(), graph_error: Some(error) });
        }
    };

    let base = project.board.baseline.as_ref().map_or(electrical.nets.len(), |b| b.nets.len());

    // Map each graph network to its active registry record (matching both `selection.rs` and
    // `bulk_classes.rs`) in one cooperative pass over `net_registry.records`.
    let mut active_by_network = BTreeMap::<usize, Uuid>::new();
    let mut first_active_by_network = BTreeMap::<usize, Uuid>::new();
    for record in project.net_registry.records.iter() {
        crate::board::work::yield_unit().await;
        if matches!(record.state, super::State::Active {})
            && let Some(network) = graph.network(&record.primary)
        {
            active_by_network.insert(network, record.id);
            first_active_by_network.entry(network).or_insert(record.id);
        }
    }

    // Collect terminal anchors once for both intent aliasing and board membership authority.
    let mut terminals_active = BTreeMap::<(u64, &str), Option<Uuid>>::new();
    let mut current_terminals = BTreeMap::<(u64, &str), BTreeSet<usize>>::new();
    let mut live_members = BTreeMap::<usize, BTreeSet<usize>>::new();
    let has_baseline = terminal_nets.is_some();
    for (anchor, &net_idx) in &graph.by_anchor {
        crate::board::work::yield_unit().await;
        if anchor.kind != AnchorKind::Terminal {
            continue;
        }
        if has_baseline {
            if need_intent && !project.net_registry.records.is_empty() {
                terminals_active.insert((anchor.object, anchor.terminal.as_str()), active_by_network.get(&net_idx).copied());
            }
            current_terminals.entry((anchor.object, anchor.terminal.as_str())).or_default().insert(net_idx);
        } else if let Some(member) = endpoint(project, anchor).and_then(|pin| electrical.overview_net_index(pin)) {
            live_members.entry(member).or_default().insert(net_idx);
        }
    }

    // Single cooperative pass over accepted terminals (reusing `terminal_nets`) for both
    // `accepted_ids` (intent aliasing) and `accepted_members` (split/bare-branch detection).
    let mut accepted_ids = BTreeMap::<usize, BTreeSet<Option<Uuid>>>::new();
    let mut accepted_members = BTreeMap::<usize, (BTreeSet<usize>, bool)>::new();
    if let Some(accepted) = terminal_nets.as_deref() {
        let track_intent = need_intent && !project.net_registry.records.is_empty();
        for (key, member) in accepted.iter() {
            crate::board::work::yield_unit().await;
            if track_intent {
                accepted_ids.entry(member).or_default().insert(terminals_active.get(&key).copied().flatten());
            }
            let (indices, unsupported) = accepted_members.entry(member).or_default();
            match current_terminals.get(&key) {
                Some(found) => indices.extend(found),
                None => *unsupported = true,
            }
        }
    }

    // Build `intent` cooperatively when local nets or explicit via assignments exist.
    if need_intent && !project.net_registry.records.is_empty() {
        for (offset, record) in project.net_registry.records.iter().enumerate() {
            crate::board::work::yield_unit().await;
            if !matches!(record.state, super::State::Active {}) {
                continue;
            }
            let Some(network) = graph.network(&record.primary).and_then(|index| graph.networks.get(index)) else {
                continue;
            };
            let mut raw = BTreeSet::new();
            let mut electrical_net = None;
            for a in &network.anchors {
                crate::board::work::yield_unit().await;
                let live_net = endpoint(project, a).and_then(|ep| electrical.overview_net_index(ep));
                if electrical_net.is_none() {
                    electrical_net = live_net;
                }
                let mapped = match terminal_nets.as_deref() {
                    Some(accepted) if a.kind == AnchorKind::Terminal => accepted.get(a.object, &a.terminal),
                    Some(_) => None,
                    None => live_net,
                };
                if let Some(m) = mapped {
                    raw.insert(m);
                }
            }
            let alias = raw.first().copied().filter(|member| {
                raw.len() == 1
                    && terminal_nets
                        .as_ref()
                        .is_none_or(|_| accepted_ids.get(member).is_some_and(|set| set.len() == 1 && set.contains(&Some(record.id))))
            });
            let member = alias.unwrap_or(base + offset);
            let display_name = electrical_net
                .map(|n| electrical.net_name(n))
                .unwrap_or_else(|| record.generated_number.map(super::numbering::name).unwrap_or_else(|| "Unresolved net".into()));
            let name = alias.and_then(|n| project.board.baseline.as_ref()?.net_name(n)).unwrap_or(display_name);
            intent.ids.insert(record.id, member);
            intent.names.insert(member, name);
        }
    }

    // Pre-resolve every board membership to its exact `resolve_board_membership` outcome.
    let mut targets = BTreeMap::new();
    let resolve_indices = |indices: BTreeSet<usize>| -> ResolvedBoardMembership {
        if indices.len() > 1 {
            return ResolvedBoardMembership::Unavailable(
                "Selection spans distinct intended nets or a pending connectivity split. Update the board or select one current net.".into(),
            );
        }
        let Some(&net_idx) = indices.first() else {
            return ResolvedBoardMembership::Unassigned;
        };
        let meaningful = graph.networks.get(net_idx).is_some_and(|net| net.meaningful() && net.anchors.first().is_some());
        if !meaningful {
            return ResolvedBoardMembership::Unassigned;
        }
        match first_active_by_network.get(&net_idx) {
            Some(&net_id) => {
                let active = project.net_registry.record(net_id).is_some_and(|record| matches!(record.state, super::State::Active {}));
                if active {
                    ResolvedBoardMembership::Persistent(net_id)
                } else {
                    ResolvedBoardMembership::Unavailable("The selected copper object belongs to a retired or ambiguous net identity.".into())
                }
            }
            None => ResolvedBoardMembership::Derived,
        }
    };

    // Synthetic intent memberships (`member >= base`) take precedence in `net_class_target_for_board_membership`.
    // In `intent.ids.iter().find(...)`, `BTreeMap` iteration is ascending by `Uuid`, so `or_insert` matches `.find()`.
    for (&net, &member) in &intent.ids {
        crate::board::work::yield_unit().await;
        if member >= base {
            targets.entry(member).or_insert_with(|| {
                let active = project.net_registry.record(net).is_some_and(|record| matches!(record.state, super::State::Active {}));
                if active {
                    ResolvedBoardMembership::Persistent(net)
                } else {
                    ResolvedBoardMembership::Unavailable("The selected copper object belongs to a retired or ambiguous net identity.".into())
                }
            });
        }
    }

    if has_baseline {
        for (member, (indices, unsupported)) in accepted_members {
            crate::board::work::yield_unit().await;
            if targets.contains_key(&member) {
                continue;
            }
            let resolved = if unsupported && !indices.is_empty() {
                ResolvedBoardMembership::Unavailable(
                    "Accepted copper includes terminals outside its current supported net. Update the board before assigning classes.".into(),
                )
            } else {
                resolve_indices(indices)
            };
            if !matches!(resolved, ResolvedBoardMembership::Unassigned) {
                targets.insert(member, resolved);
            }
        }
    } else {
        for (member, indices) in live_members {
            crate::board::work::yield_unit().await;
            if targets.contains_key(&member) {
                continue;
            }
            let resolved = resolve_indices(indices);
            if !matches!(resolved, ResolvedBoardMembership::Unassigned) {
                targets.insert(member, resolved);
            }
        }
        // Baseline-free fallback for label/port-only active via targets (`baseline_free_via_class_target`).
        let mut via_targets = BTreeMap::<usize, BTreeSet<Uuid>>::new();
        for via in &project.board.vias {
            crate::board::work::yield_unit().await;
            if let Some(address) = via.net_assignment
                && project.via_net_state(address) == "active"
                && let Some(&member) = intent.ids.get(&address.net)
            {
                via_targets.entry(member).or_default().insert(address.net);
            }
        }
        for (member, nets) in via_targets {
            crate::board::work::yield_unit().await;
            if targets.contains_key(&member) {
                continue;
            }
            let resolved = if nets.len() > 1 {
                ResolvedBoardMembership::Unavailable("Selected copper has distinct active via net targets.".into())
            } else if let Some(&net) = nets.first() {
                let active = project.net_registry.record(net).is_some_and(|record| matches!(record.state, super::State::Active {}));
                if active {
                    ResolvedBoardMembership::Persistent(net)
                } else {
                    ResolvedBoardMembership::Unavailable("The selected copper object belongs to a retired or ambiguous net identity.".into())
                }
            } else {
                ResolvedBoardMembership::Unassigned
            };
            if !matches!(resolved, ResolvedBoardMembership::Unassigned) {
                targets.insert(member, resolved);
            }
        }
    }

    Arc::new(BoardNetAuthority { terminal_nets, intent, targets, graph_error: None })
}

/// Current physical component terminals, labels and interfaces retain their exact endpoint
/// identities; codec-only junction anchors never become editable class targets.
fn endpoint(project: &Project, anchor: &Anchor) -> Option<WireEndpoint> {
    match anchor.kind {
        AnchorKind::Terminal => project.component_terminal(anchor.object, &anchor.terminal).map(WireEndpoint::Terminal),
        AnchorKind::Label => Some(WireEndpoint::NetLabel(anchor.object)),
        AnchorKind::Port => Some(WireEndpoint::Label(anchor.object)),
        AnchorKind::Junction => None,
    }
}

/// A selection must prove exactly one current meaningful network. Names and traversal order
/// never choose a winner; empty/bare geometry is unavailable and competing groups are explicit.
fn target(graph: &Graph, indices: BTreeSet<usize>) -> Result<Option<ClassTarget>, CommandError> {
    if indices.len() > 1 {
        return Err(CommandError::Unavailable(
            "Selection spans distinct intended nets or a pending connectivity split. Update the board or select one current net.".into(),
        ));
    }
    Ok(indices
        .first()
        .and_then(|index| graph.networks.get(*index))
        .filter(|net| net.meaningful())
        .and_then(|net| net.anchors.first())
        .cloned()
        .map(|anchor| ClassTarget::Derived { anchor }))
}

impl Project {
    /// Resolve a selected schematic endpoint (including an attached junction) to one supported
    /// current class target. Foreign/missing endpoints fail; bare pins and free wire groups
    /// return None. The read neither allocates identities nor changes history or saved bytes.
    pub fn net_class_target_for_endpoint(&self, sheet: SheetTarget, selected: WireEndpoint) -> Result<Option<ClassTarget>, CommandError> {
        self.net_class_targets_for_endpoints(sheet, [selected]).map(|mut targets| targets.pop().flatten())
    }

    /// Resolve selected wire and label endpoints together using one graph for the entire sheet selection.
    pub fn net_class_targets_for_endpoints(
        &self,
        sheet: SheetTarget,
        selected: impl IntoIterator<Item = WireEndpoint>,
    ) -> Result<Vec<Option<ClassTarget>>, CommandError> {
        let own = self.for_sheet(sheet).ok_or_else(|| CommandError::NotFound("Unknown selection sheet.".into()))?;
        let graph = Graph::build(self).map_err(CommandError::InvalidParams)?;
        let junctions = std::cell::OnceCell::new();
        selected
            .into_iter()
            .map(|selected| {
                if own.endpoint_position(selected).is_none() {
                    return Err(CommandError::NotFound("Unknown or foreign selected endpoint.".into()));
                }
                if let Some(anchor) = graph.endpoint_anchor(sheet, selected) {
                    return target(&graph, graph.network(anchor).into_iter().collect());
                }
                let (electrical, by_net) = junctions.get_or_init(|| {
                    let electrical = self.electrical_connectivity();
                    let mut by_net = BTreeMap::<_, BTreeSet<_>>::new();
                    for (anchor, index) in &graph.by_anchor {
                        if let Some(net) = endpoint(self, anchor).and_then(|endpoint| electrical.net_index_for_endpoint(endpoint)) {
                            by_net.entry(net).or_default().insert(*index);
                        }
                    }
                    (electrical, by_net)
                });
                let indices = electrical.net_index_for_endpoint(selected).and_then(|net| by_net.get(&net));
                target(&graph, indices.cloned().unwrap_or_default())
            })
            .collect()
    }

    /// Convert one accepted physical membership into current logical authority. Pending splits
    /// can leave multiple current networks on accepted copper; refuse rather than assigning one
    /// branch by name. The membership is snapshot-local and must come from this board geometry.
    pub(crate) fn net_class_target_for_board_membership(&self, membership: usize) -> Result<Option<ClassTarget>, CommandError> {
        let intent = self.board_intent_memberships();
        let base = self.board.baseline.as_ref().map_or_else(|| self.borrowed_electrical_connectivity().nets.len(), |b| b.nets.len());
        if let Some((&net, _)) = intent.ids.iter().find(|(_, member)| **member == membership && membership >= base) {
            return Ok(Some(ClassTarget::Persistent { project: self.id, scope: self.net_scope(), net }));
        }
        let graph = Graph::build(self).map_err(CommandError::InvalidParams)?;
        let accepted = self.board.baseline.as_ref().map(|baseline| baseline.terminal_net_index());
        let has_baseline = accepted.is_some();
        let electrical = (!has_baseline).then(|| self.borrowed_electrical_connectivity());
        // Identity projection omits bare terminals. Retain accepted physical terminals in
        // split evidence so a detached bare branch cannot silently disappear from authority.
        let mut indices = BTreeSet::new();
        let mut unsupported = false;
        if let Some(accepted) = accepted {
            let mut current = BTreeMap::<_, BTreeSet<_>>::new();
            for (anchor, index) in &graph.by_anchor {
                if anchor.kind == AnchorKind::Terminal {
                    current.entry((anchor.object, anchor.terminal.as_str())).or_default().insert(*index);
                }
            }
            for ((component, terminal), net) in accepted {
                if net != membership {
                    continue;
                }
                match current.get(&(component, terminal)) {
                    Some(found) => indices.extend(found),
                    None => unsupported = true,
                }
            }
        } else {
            for (anchor, index) in &graph.by_anchor {
                if anchor.kind == AnchorKind::Terminal
                    && electrical.and_then(|graph| endpoint(self, anchor).and_then(|pin| graph.overview_net_index(pin))) == Some(membership)
                {
                    indices.insert(*index);
                }
            }
        }
        if unsupported && !indices.is_empty() {
            return Err(CommandError::Unavailable(
                "Accepted copper includes terminals outside its current supported net. Update the board before assigning classes.".into(),
            ));
        }
        let current = target(&graph, indices)?;
        if current.is_some() || has_baseline {
            return Ok(current);
        }
        self.baseline_free_via_class_target(&intent, membership)
    }

    /// Recover assigned label/port-only authority only when one active, local via target
    /// actually uses this live electrical membership. Accepted copper never uses this fallback.
    fn baseline_free_via_class_target(
        &self,
        intent: &crate::board::via_nets::Memberships,
        membership: usize,
    ) -> Result<Option<ClassTarget>, CommandError> {
        let targets: BTreeSet<_> = self
            .board
            .vias
            .iter()
            .filter_map(|via| via.net_assignment)
            .filter(|&address| self.via_net_state(address) == "active" && intent.ids.get(&address.net) == Some(&membership))
            .map(|address| address.net)
            .collect();
        if targets.len() > 1 {
            return Err(CommandError::Unavailable("Selected copper has distinct active via net targets.".into()));
        }
        Ok(targets.first().map(|&net| ClassTarget::Persistent { project: self.id, scope: self.net_scope(), net }))
    }
}

impl Project {
    /// Resolve authored via intent to the same snapshot memberships used by board copper.
    pub(crate) fn board_intent_memberships(&self) -> crate::board::via_nets::Memberships {
        self.board_intent_memberships_with_aliases(|_, _, _, _| {})
    }

    /// Resolve authored via intent as `board_intent_memberships`, reporting each synthetic
    /// membership's resolved selector name (omitting fallback strings) and aliases.
    /// Boards without local nets or via assignments have no intent.
    pub(crate) fn board_intent_memberships_with_aliases(
        &self,
        synthetic: impl FnMut(uuid::Uuid, usize, Option<&str>, &BTreeSet<String>),
    ) -> crate::board::via_nets::Memberships {
        if !self.board_intent_is_accepted() {
            return crate::board::via_nets::Memberships::default();
        }
        self.accepted_net_memberships_with_aliases(synthetic)
    }

    /// Whether [`Self::board_intent_memberships`] returns the accepted persistent memberships:
    /// only boards with board-local nets or explicit via assignments need them. Otherwise
    /// board intent is empty and copper is named by raw baseline or schematic net indices.
    pub(crate) fn board_intent_is_accepted(&self) -> bool {
        !self.board.local_nets.is_empty() || self.board.vias.iter().any(|v| v.net_assignment.is_some())
    }

    /// Resolve active persistent net identities even on boards without authored via assignments.
    pub(crate) fn accepted_net_memberships(&self) -> crate::board::via_nets::Memberships {
        self.accepted_net_memberships_with_aliases(|_, _, _, _| {})
    }

    /// Alias a saved identity to accepted copper only with unique, complete continuation evidence.
    /// Before acceptance, a unique electrical row found by live endpoint identity suffices.
    /// Report live names only for synthetic memberships, never for accepted continuations.
    pub(crate) fn accepted_net_memberships_with_aliases(
        &self,
        mut synthetic: impl FnMut(uuid::Uuid, usize, Option<&str>, &BTreeSet<String>),
    ) -> crate::board::via_nets::Memberships {
        let mut result = crate::board::via_nets::Memberships { names: self.board.local_nets.names().collect(), ..Default::default() };
        if self.net_registry.records.is_empty() {
            return result;
        }
        let Ok(graph) = Graph::build(self) else { return result };
        let electrical = self.borrowed_electrical_connectivity();
        let accepted = self.board.baseline.as_ref().map(|b| b.terminal_net_index());
        let active: BTreeMap<_, _> = self
            .net_registry
            .records
            .iter()
            .filter(|r| matches!(r.state, super::State::Active {}))
            .filter_map(|r| Some((graph.network(&r.primary)?, r.id)))
            .collect();
        let terminals: BTreeMap<_, _> = graph
            .by_anchor
            .iter()
            .filter(|(a, _)| a.kind == AnchorKind::Terminal)
            .map(|(a, n)| ((a.object, a.terminal.as_str()), active.get(n).copied()))
            .collect();
        let mut accepted_ids = BTreeMap::<usize, BTreeSet<Option<uuid::Uuid>>>::new();
        if let Some(accepted) = &accepted {
            for (key, member) in accepted {
                accepted_ids.entry(*member).or_default().insert(terminals.get(key).copied().flatten());
            }
        }
        let base = self.board.baseline.as_ref().map_or(electrical.nets.len(), |b| b.nets.len());
        for (offset, record) in self.net_registry.records.iter().enumerate() {
            if !matches!(record.state, super::State::Active {}) {
                continue;
            }
            let Some(network) = graph.network(&record.primary).and_then(|index| graph.networks.get(index)) else { continue };
            let anchors = &network.anchors;
            let raw: BTreeSet<_> = anchors
                .iter()
                .filter_map(|a| match &accepted {
                    Some(accepted) if a.kind == AnchorKind::Terminal => accepted.get(&(a.object, a.terminal.as_str())).copied(),
                    Some(_) => None,
                    None => electrical.overview_net_index(endpoint(self, a)?),
                })
                .collect();
            let alias = raw.first().copied().filter(|member| {
                raw.len() == 1 && accepted.as_ref().is_none_or(|_| accepted_ids.get(member) == Some(&BTreeSet::from([Some(record.id)])))
            });
            let member = alias.unwrap_or(base + offset);
            let electrical_net = anchors.iter().find_map(|a| electrical.overview_net_index(endpoint(self, a)?));
            let resolved_name = electrical_net
                .and_then(|n| electrical.borrowed_net_name(n).map(str::to_owned))
                .or_else(|| record.generated_number.map(super::numbering::name));
            let display_name = electrical_net
                .map(|n| electrical.net_name(n))
                .unwrap_or_else(|| record.generated_number.map(super::numbering::name).unwrap_or_else(|| "Unresolved net".into()));
            let name = alias.and_then(|n| self.board.baseline.as_ref()?.net_name(n)).unwrap_or(display_name);
            if alias.is_none() {
                synthetic(record.id, member, resolved_name.as_deref(), &network.names);
            }
            result.ids.insert(record.id, member);
            result.names.insert(member, name);
        }
        result
    }

    /// Resolve active persistent net identities cooperatively, reusing a caller-built
    /// accepted terminal index when present and yielding between registry and anchor steps.
    /// The electrical connectivity build is not divided: with a nonempty registry and a cold
    /// snapshot cache, the first `GraphBuilder` step builds it for the whole project in one poll.
    pub(crate) async fn board_intent_memberships_cooperative(
        &self,
        accepted: Option<&BTreeMap<(u64, &str), usize>>,
    ) -> crate::board::via_nets::Memberships {
        use crate::board::work::yield_unit;

        let mut result = crate::board::via_nets::Memberships::default();
        if !self.board.local_nets.is_empty() {
            for (member, name) in self.board.local_nets.names() {
                yield_unit().await;
                result.names.insert(member, name);
            }
        }
        if self.net_registry.records.is_empty() {
            return result;
        }
        let mut builder = super::graph::GraphBuilder::default();
        let graph = loop {
            yield_unit().await;
            match builder.step(self) {
                Ok(Some(graph)) => break graph,
                Ok(None) => {}
                Err(_) => return result,
            }
        };
        let electrical = self.borrowed_electrical_connectivity();
        let mut active = BTreeMap::new();
        for record in self.net_registry.records.iter() {
            yield_unit().await;
            if matches!(record.state, super::State::Active {})
                && let Some(network) = graph.network(&record.primary)
            {
                active.insert(network, record.id);
            }
        }
        let mut terminals = BTreeMap::new();
        for (anchor, network) in &graph.by_anchor {
            yield_unit().await;
            if anchor.kind == AnchorKind::Terminal {
                terminals.insert((anchor.object, anchor.terminal.as_str()), active.get(network).copied());
            }
        }
        let mut accepted_ids = BTreeMap::<usize, BTreeSet<Option<uuid::Uuid>>>::new();
        if let Some(accepted) = accepted {
            for (key, member) in accepted {
                yield_unit().await;
                accepted_ids.entry(*member).or_default().insert(terminals.get(key).copied().flatten());
            }
        }
        let base = self.board.baseline.as_ref().map_or(electrical.nets.len(), |b| b.nets.len());
        for (offset, record) in self.net_registry.records.iter().enumerate() {
            yield_unit().await;
            if !matches!(record.state, super::State::Active {}) {
                continue;
            }
            let Some(network) = graph.network(&record.primary).and_then(|index| graph.networks.get(index)) else { continue };
            let anchors = &network.anchors;
            let mut raw = BTreeSet::new();
            let mut electrical_net = None;
            for anchor in anchors {
                yield_unit().await;
                let electrical_for_anchor = || endpoint(self, anchor).and_then(|end| electrical.overview_net_index(end));
                let first_lookup = if electrical_net.is_none() {
                    let found = electrical_for_anchor();
                    electrical_net = found;
                    Some(found)
                } else {
                    None
                };
                let member = match accepted {
                    Some(accepted) if anchor.kind == AnchorKind::Terminal => accepted.get(&(anchor.object, anchor.terminal.as_str())).copied(),
                    Some(_) => None,
                    None => first_lookup.unwrap_or_else(electrical_for_anchor),
                };
                if let Some(member) = member {
                    raw.insert(member);
                }
            }
            let alias = raw.first().copied().filter(|member| {
                raw.len() == 1
                    && accepted.is_none_or(|_| accepted_ids.get(member).is_some_and(|ids| ids.len() == 1 && ids.contains(&Some(record.id))))
            });
            let member = alias.unwrap_or(base + offset);
            let name = electrical_net
                .map(|n| electrical.net_name(n))
                .unwrap_or_else(|| record.generated_number.map(super::numbering::name).unwrap_or_else(|| "Unresolved net".into()));
            let name = alias.and_then(|n| self.board.baseline.as_ref()?.net_name(n)).unwrap_or(name);
            result.ids.insert(record.id, member);
            result.names.insert(member, name);
        }
        result
    }
}
