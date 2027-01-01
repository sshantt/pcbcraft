//! Stable presentation numbers share persistent net ownership rather than component references.
use super::{Anchor, Record, Registry, State, graph::Network};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Reject explicit null and zero; omission remains the exact older-record vocabulary.
pub(super) fn stored_number<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<u32>, D::Error> {
    let number = <u32 as serde::Deserialize>::deserialize(de)?;
    if number == 0 {
        return Err(serde::de::Error::custom("Generated net numbers must be positive."));
    }
    Ok(Some(number))
}

/// Reserve a new number beyond every live and historical number; overflow refuses publication.
pub(super) fn allocate(last: &mut u32) -> Result<u32, String> {
    *last = last.checked_add(1).ok_or("Generated net number space is exhausted.")?;
    Ok(*last)
}

/// A read-only adoption plan. Legacy numbers are deterministic until an authored transaction
/// persists them; that transaction plans against its before graph before any anchors disappear.
pub(super) struct Plan {
    pub records: BTreeMap<Uuid, u32>,
    pub networks: Vec<Option<u32>>,
    /// Active UUIDs whose primary is present, indexed into the supplied networks.
    pub active_networks: BTreeMap<Uuid, usize>,
}

/// Number existing identities first, preserving all stored values, then legacy derived networks
/// in canonical anchor order. No registry mutation, ID allocation or document adoption occurs.
pub(super) fn plan(registry: &Registry, networks: &[Network]) -> Result<Plan, String> {
    let mut used = BTreeSet::new();
    for number in registry.records.iter().filter_map(|record| record.generated_number) {
        if number == 0 || !used.insert(number) {
            return Err("Generated net numbers must be positive and unique, including retired identities.".into());
        }
    }
    let mut last = used.last().copied().unwrap_or(0);
    let mut records = BTreeMap::new();
    for record in registry.records.iter() {
        let number = match record.generated_number {
            Some(number) => number,
            None => allocate(&mut last)?,
        };
        records.insert(record.id, number);
    }
    let active: BTreeMap<&Anchor, &Record> =
        registry.records.iter().filter(|record| matches!(record.state, State::Active {})).map(|r| (&r.primary, r)).collect();
    let mut order: Vec<_> = networks.iter().enumerate().filter(|(_, network)| network.meaningful()).collect();
    order.sort_by_key(|(_, network)| network.anchors.first());
    let mut numbered = vec![None; networks.len()];
    let mut active_networks = BTreeMap::new();
    for (index, network) in order {
        numbered[index] = Some(match network.anchors.iter().find_map(|anchor| active.get(anchor)) {
            Some(record) => {
                active_networks.insert(record.id, index);
                records[&record.id]
            }
            None => allocate(&mut last)?,
        });
    }
    Ok(Plan { records, networks: numbered, active_networks })
}

/// Cooperative version of [`plan`] yielding once per registry record, network and
/// candidate anchor. An ordered map replaces the final sort, which could not yield.
pub(super) async fn plan_async(registry: &Registry, networks: &[Network]) -> Result<Plan, String> {
    let mut used = BTreeSet::new();
    for record in registry.records.iter() {
        crate::board::work::yield_unit().await;
        if let Some(number) = record.generated_number
            && (number == 0 || !used.insert(number))
        {
            return Err("Generated net numbers must be positive and unique, including retired identities.".into());
        }
    }
    let mut last = used.last().copied().unwrap_or(0);
    let mut records = BTreeMap::new();
    for record in registry.records.iter() {
        crate::board::work::yield_unit().await;
        let number = match record.generated_number {
            Some(number) => number,
            None => allocate(&mut last)?,
        };
        records.insert(record.id, number);
    }
    let mut active = BTreeMap::<&Anchor, &Record>::new();
    for record in registry.records.iter() {
        crate::board::work::yield_unit().await;
        if matches!(record.state, State::Active {}) {
            active.insert(&record.primary, record);
        }
    }
    let mut order = BTreeMap::new();
    let mut numbered = Vec::with_capacity(networks.len());
    for (index, network) in networks.iter().enumerate() {
        crate::board::work::yield_unit().await;
        numbered.push(None);
        if network.meaningful() {
            order.insert((network.anchors.first(), index), network);
        }
    }
    let mut active_networks = BTreeMap::new();
    for ((_, index), network) in order {
        crate::board::work::yield_unit().await;
        let mut record = None;
        for anchor in &network.anchors {
            crate::board::work::yield_unit().await;
            record = active.get(anchor);
            if record.is_some() {
                break;
            }
        }
        numbered[index] = Some(match record {
            Some(record) => {
                active_networks.insert(record.id, index);
                records[&record.id]
            }
            None => allocate(&mut last)?,
        });
    }
    Ok(Plan { records, networks: numbered, active_networks })
}

/// A short neutral label whose identity never encodes component references or pin names.
pub(super) fn name(number: u32) -> String {
    format!("Net-{number:04}")
}
