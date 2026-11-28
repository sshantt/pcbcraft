//! Placed net ties: footprints whose definition declares that their copper joins named nets.
//!
//! A part is a net tie when the footprint it is placed with declares one, so the instance
//! carries no extra attribute. Each tied pad keeps its own net; this read lists the nets that
//! meet in the tie and never merges them.

use super::view::BoardView;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

/// One tied pad of a placed net tie and the net it belongs to, if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TiedPad {
    pub pad: String,
    /// The pad's net in the same snapshot-local naming as the board's pads; none when unconnected.
    pub net: Option<String>,
}

/// A placed footprint whose definition declares a net tie.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetTieView {
    pub footprint: String,
    pub component: String,
    pub reference: String,
    /// Tied pads in their declared order.
    pub pads: Vec<TiedPad>,
    /// Distinct names of the nets the tie joins, sorted.
    pub nets: Vec<String>,
}

impl BoardView<'_> {
    /// List placed net ties in placement-number order with the nets of their tied pads. Placements whose
    /// definition declares no tie are skipped; a tied pad without a net is listed with none.
    pub fn net_ties(self) -> Vec<NetTieView> {
        let project = self.project();
        let board = &project.board;
        let tie_definitions: BTreeMap<(&str, &str, u32), &super::definition::NetTie> = board
            .definitions
            .iter()
            .filter_map(|((library, id, revision), definition)| Some(((library.as_str(), id.as_str(), *revision), definition.net_tie.as_ref()?)))
            .collect();
        if tie_definitions.is_empty() {
            return Vec::new();
        }
        let baseline = board.baseline.as_deref();
        // Avoid constructing the accepted index or sheet projections if none of the pinned ties is placed.
        let mut accepted = None;
        let mut symbol_sheets: BTreeMap<u64, Option<usize>> = BTreeMap::new();
        let mut sheet_projections: BTreeMap<usize, crate::Project> = BTreeMap::new();
        board
            .footprints()
            .iter()
            .filter_map(|placement| {
                #[cfg(test)]
                PLACEMENTS_SCANNED.set(PLACEMENTS_SCANNED.get() + 1);
                let library = placement.library.as_deref()?;
                let tie = *tie_definitions.get(&(library, placement.definition.as_str(), placement.definition_revision))?;
                let owner = placement.schematic_owner()?;
                let reference = project
                    .components
                    .get(&owner)
                    .map(|part| part.reference())
                    .or_else(|| baseline?.components.get(&owner).map(|part| part.reference.as_str()))?;
                let pins = placement.terminals_by_pad();
                let live = baseline.is_none().then(|| project.first_component_terminals(owner));
                let pads: Vec<_> = tie
                    .pads
                    .iter()
                    .map(|number| {
                        #[cfg(test)]
                        PAD_MEMBERS_VISITED.set(PAD_MEMBERS_VISITED.get() + 1);
                        let net = pins.get(number.as_str()).and_then(|&pin| {
                            if let Some(baseline) = baseline {
                                let index = accepted.get_or_insert_with(|| baseline.terminal_net_index());
                                index.get(&(owner, pin)).and_then(|index| baseline.net_name(*index))
                            } else {
                                let &terminal = live.as_ref()?.get(pin)?;
                                let sheet_index = (*symbol_sheets.entry(terminal.symbol).or_insert_with(|| {
                                    project
                                        .sheets
                                        .iter()
                                        .position(|sheet| sheet.symbols.binary_search_by_key(&terminal.symbol, |symbol| symbol.ordinal).is_ok())
                                }))?;
                                let projection = match sheet_projections.entry(sheet_index) {
                                    Entry::Occupied(entry) => entry.into_mut(),
                                    Entry::Vacant(entry) => {
                                        #[cfg(test)]
                                        LIVE_SHEET_PROJECTIONS.set(LIVE_SHEET_PROJECTIONS.get() + 1);
                                        let target = crate::SheetTarget { project: project.id, sheet: project.sheets[sheet_index].sheet_id };
                                        entry.insert(project.for_sheet(target)?)
                                    }
                                };
                                let connectivity = projection.connectivity();
                                let index = connectivity.net_index_for(terminal)?;
                                Some(connectivity.net_name(index))
                            }
                        });
                        TiedPad { pad: number.clone(), net }
                    })
                    .collect();
                let nets = pads.iter().filter_map(|pad| pad.net.as_ref()).collect::<BTreeSet<_>>().into_iter().cloned().collect();
                Some(NetTieView {
                    footprint: format!("footprint-{}", placement.id),
                    component: format!("component-{owner}"),
                    reference: reference.into(),
                    pads,
                    nets,
                })
            })
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    static PAD_MEMBERS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PLACEMENTS_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LIVE_SHEET_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
