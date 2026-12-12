//! Cooperative evaluation. The future retains loop cursors across editor polls; only `step`
//! drives it. Every visit to a project-sized collection first acquires one allowance.
mod net_names;

use super::*;
use crate::schematic::{Point, WireEndpoint, wiring::PinNumber};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::{Future, poll_fn},
    pin::Pin,
    sync::atomic::AtomicUsize,
    task::{Context, Poll, Waker},
};

#[derive(Default)]
struct Meter {
    left: AtomicUsize,
    stage: AtomicUsize,
    pins: AtomicUsize,
    name_details: AtomicUsize,
    discard: AtomicBool,
}
impl Meter {
    async fn visit(&self) {
        poll_fn(|_| {
            let left = self.left.load(Ordering::Relaxed);
            if left == 0 {
                Poll::Pending
            } else {
                self.left.store(left - 1, Ordering::Relaxed);
                Poll::Ready(())
            }
        })
        .await
    }
    async fn pin(&self) {
        self.visit().await;
        self.pins.fetch_add(1, Ordering::Relaxed);
    }
    fn note_name_detail(&self) {
        self.name_details.fetch_add(1, Ordering::Relaxed);
    }
}

type Evaluation = Pin<Box<dyn Future<Output = Option<Report>> + Send>>;

/// An explicitly polled computation on one immutable snapshot. On interactive threads use
/// `discard` followed by `step` to release partial indexes without blocking on their teardown.
pub struct ErcJob {
    source: ErcSource,
    meter: Arc<Meter>,
    evaluation: Option<Evaluation>,
    report: Option<Report>,
}
impl ErcJob {
    pub(super) fn new(source: ErcSource) -> Self {
        let meter = Arc::new(Meter::default());
        let evaluation = Box::pin(evaluate(source.snapshot.clone(), source.revision, meter.clone()));
        Self { source, meter, evaluation: Some(evaluation), report: None }
    }
    pub fn source(&self) -> &ErcSource {
        &self.source
    }
    /// Placed and logical pins visited in project order, including cold contact preparation.
    pub fn pin_visits(&self) -> usize {
        self.meter.pins.load(Ordering::Relaxed)
    }
    /// Retained net-name conflict findings whose detail payloads were constructed.
    pub fn name_details_built(&self) -> usize {
        self.meter.name_details.load(Ordering::Relaxed)
    }
    pub fn progress(&self) -> ErcProgress {
        let completed = self.meter.stage.load(Ordering::Relaxed);
        let stage = match completed {
            0 => "Indexing contacts",
            1 => "Indexing placed pins",
            n if n == RULES.len() + 2 => "Releasing check indexes",
            n => RULES.get(n - 2).map_or("Done", |r| r.title),
        };
        ErcProgress { revision: self.source.revision, stage, completed, total: 3 + RULES.len() }
    }
    /// Visit at most `budget.max(1)` project records (including individual pins, wire ends
    /// and junctions). This is not a wall-clock bound: lookups and bounded report details vary.
    pub fn step(&mut self, budget: usize) -> bool {
        let Some(future) = self.evaluation.as_mut() else { return true };
        self.meter.left.store(budget.max(1), Ordering::Relaxed);
        match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Pending => false,
            Poll::Ready(report) => {
                self.report = report;
                self.evaluation = None;
                true
            }
        }
    }
    /// Stop evaluating immediately. Keep stepping to retire partial indexes in bounded batches;
    /// a discarded job never yields a report, even if evaluation already reached cleanup.
    pub fn discard(&mut self) {
        self.meter.discard.store(true, Ordering::Relaxed);
        self.report = None;
    }
    pub fn run_cancellable(mut self, cancelled: &AtomicBool) -> Option<Report> {
        while !cancelled.load(Ordering::Relaxed) {
            if self.step(256) {
                return (!cancelled.load(Ordering::Relaxed)).then(|| self.take_report()).flatten();
            }
        }
        None
    }
    pub fn take_report(&mut self) -> Option<Report> {
        self.report.take()
    }
}

// Independent of the allowance: instrument the collection items as the kernels consume
// them. The allowance-one regression checks deltas for setup, indexing and both rules.
#[cfg(test)]
thread_local! { pub(super) static OBSERVED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[inline]
fn observe<T>(item: T) -> T {
    #[cfg(test)]
    OBSERVED.set(OBSERVED.get() + 1);
    item
}

type PinId = (u64, PinNumber);
type Position = (usize, i64, i64);
fn position(sheet: usize, point: Point) -> Position {
    (sheet, point.x_nm, point.y_nm)
}
fn pin_position(symbol: &crate::schematic::SymbolPlacement, offset: Point) -> Point {
    let (x, y) = crate::schematic::place(offset.x_nm, offset.y_nm, symbol.turns(), symbol.is_mirrored());
    Point { x_nm: symbol.position.x_nm + x, y_nm: symbol.position.y_nm + y }
}

/// These two rules ask only whether a logical pin is on any net, and whether that net has
/// a wire terminal or name. A wire at the pin or a named anchor at its position sets both.
/// The only remaining way out of the pin is a shared contact within a v7 unit. Propagate
/// the two bits across those contacts, keying by logical pin so repeated units are aliases,
/// not evidence of connection. No full inspector graph, display names or route scans needed.
#[derive(Default)]
struct Contacts<'a> {
    sheets: BTreeMap<uuid::Uuid, usize>,
    local: BTreeMap<(i64, i64), PinId>,
    by_number: BTreeMap<&'a str, &'a crate::schematic::PinDefinition>,
    parent: BTreeMap<PinId, PinId>,
    size: BTreeMap<PinId, usize>,
    shared: BTreeSet<PinId>,
    wired: BTreeSet<PinId>,
    named: BTreeSet<Position>,
    bus_entry_ends: BTreeSet<Position>,
    wire_ends: BTreeMap<(usize, u64), (usize, u64)>,
    first_authored: Option<&'a str>,
    multiple_authored: bool,
}
impl<'a> Contacts<'a> {
    fn note_authored(&mut self, name: &'a str) {
        if !self.multiple_authored {
            match self.first_authored {
                None => self.first_authored = Some(name),
                Some(first) if first != name => self.multiple_authored = true,
                Some(_) => {}
            }
        }
    }
    fn root(&self, mut pin: PinId) -> PinId {
        while let Some(&next) = self.parent.get(&pin) {
            pin = next;
        }
        pin
    }
    fn join(&mut self, a: PinId, b: PinId) {
        self.shared.extend([a, b]);
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        if self.size.get(&a).unwrap_or(&1) < self.size.get(&b).unwrap_or(&1) {
            std::mem::swap(&mut a, &mut b);
        }
        let size = self.size.remove(&b).unwrap_or(1);
        *self.size.entry(a).or_insert(1) += size;
        self.parent.insert(b, a);
    }
    async fn build(&mut self, project: &'a Project, index: &mut no_connect::PinConnectivity, meter: &Meter) {
        for (si, sheet) in project.sheets.iter().enumerate() {
            meter.visit().await;
            self.sheets.insert(observe(sheet.sheet_id), si);
            for label in sheet.net_labels.iter() {
                meter.visit().await;
                if label.style.contact() {
                    self.named.insert(position(si, label.at));
                    self.note_authored(&label.name);
                }
            }
            for (i, symbol) in sheet.symbols.iter().enumerate() {
                meter.visit().await;
                index.locate(observe(symbol.ordinal), si, i);
                for pin in symbol.unit_definition().pins() {
                    meter.pin().await;
                    let Some(number) = PinNumber::new(&observe(pin).number) else { continue };
                    if symbol.definition.power_terminal() == Some(pin.number.as_str()) {
                        self.named.insert(position(si, pin_position(symbol, pin.offset)));
                        if let Some(component) = project.components.get(&symbol.component) {
                            self.note_authored(component.value());
                        }
                    }
                    if symbol.definition.format_version >= 7
                        && let Some(previous) = self.local.insert((pin.offset.x_nm, pin.offset.y_nm), (symbol.component, number))
                    {
                        self.join(previous, (symbol.component, number));
                    }
                }
                while !self.local.is_empty() {
                    meter.visit().await;
                    let _ = self.local.pop_first();
                }
            }
        }
        for (si, sheet) in project.sheets.iter().enumerate() {
            meter.visit().await;
            for wire in sheet.wires.iter() {
                for end in wire.endpoints() {
                    meter.visit().await;
                    match observe(end) {
                        WireEndpoint::Junction(id) => self.wire_ends.entry((si, id)).or_insert((0, wire.ordinal())).0 += 1,
                        WireEndpoint::Terminal(t) => {
                            if let Some((s, i)) = index.location(t.symbol)
                                && let Some(n) = PinNumber::new(t.number())
                            {
                                self.wired.insert(self.root((project.sheets[s].symbols[i].component, n)));
                            }
                        }
                        _ => {}
                    }
                }
            }
            // A named anchor may sit on any appearance, including a different unit of a
            // shared pin. Collect all such seeds before reading any group's final bits.
            if !self.named.is_empty() {
                for symbol in sheet.symbols.iter() {
                    meter.visit().await;
                    for pin in symbol.unit_definition().pins() {
                        meter.pin().await;
                        if self.named.contains(&position(si, pin_position(symbol, observe(pin).offset)))
                            && let Some(n) = PinNumber::new(&pin.number)
                        {
                            self.wired.insert(self.root((symbol.component, n)));
                        }
                    }
                }
            }
        }
        meter.stage.store(1, Ordering::Relaxed);
        for ((component, _), &id) in project.units.iter() {
            meter.visit().await;
            let Some((s, i)) = index.location(id) else { continue };
            for (p, pin) in project.sheets[s].symbols[i].unit_definition().pins().iter().enumerate() {
                meter.pin().await;
                let Some(n) = PinNumber::new(&pin.number) else { continue };
                let key = (*component, n);
                let wired = self.wired.contains(&self.root(key));
                index.locate_pin(*component, n, id, observe(p), wired || self.shared.contains(&key), wired);
            }
        }
    }
    async fn wire_findings(&mut self, project: &Project, report: &mut no_connect::Report, meter: &Meter) {
        for (si, sheet) in project.sheets.iter().enumerate() {
            meter.visit().await;
            let target = crate::SheetTarget { project: project.id(), sheet: sheet.sheet_id };
            for label in sheet.labels.iter() {
                meter.visit().await;
                self.named.insert(position(si, label.at));
            }
            for block in sheet.subsheets.iter() {
                meter.visit().await;
                if let Some(&ci) = self.sheets.get(&block.child) {
                    meter.visit().await;
                    let child = observe(&project.sheets[ci]);
                    use crate::schematic::GRID_NM;
                    let authored = block.size.unwrap_or(Point { x_nm: 16 * GRID_NM, y_nm: 10 * GRID_NM });
                    let mut size = Point { x_nm: authored.x_nm.max(8 * GRID_NM), y_nm: authored.y_nm.max(6 * GRID_NM) };
                    for label in child.labels.iter() {
                        meter.visit().await;
                        label.grow_parent_size(&mut size);
                    }
                    for label in child.labels.iter() {
                        meter.visit().await;
                        self.named.insert(position(si, label.parent_appearance(block.at, size).at));
                    }
                }
            }
            for entry in sheet.bus_entries.iter() {
                meter.visit().await;
                let end = position(si, observe(entry).wire_end());
                self.named.insert(end);
                self.bus_entry_ends.insert(end);
            }
            for (&id, &at) in sheet.junctions.iter() {
                meter.visit().await;
                let Some(&(degree, owner)) = self.wire_ends.get(&(si, observe(id))) else { continue };
                let marked = sheet.no_connect_ends.contains(&id);
                let free = degree == 1;
                let on_bus_entry = self.bus_entry_ends.contains(&position(si, at));
                if marked || (free && !self.named.contains(&position(si, at))) {
                    report.wire_end(id, marked, free && !on_bus_entry, no_connect::WireAppearance { sheet: target, wire: format!("wire-{owner}"), at });
                }
            }
        }
        report.truncated = report.total_findings > report.findings.len() + report.wire_findings.len()
            || report.total_markers > report.markers.len() + report.wire_markers.len();
    }
}

async fn collect<'a>(
    project: &'a Project,
    revision: u64,
    meter: &Meter,
    contacts: &mut Contacts<'a>,
    index: &mut no_connect::PinConnectivity,
    net_names_work: &mut net_names::NetNamesWork,
) -> Report {
    contacts.build(project, index, meter).await;
    let mut rules = Vec::new();
    for (i, rule) in RULES.iter().enumerate() {
        meter.stage.store(2 + i, Ordering::Relaxed);
        let result = match rule.kind {
            RuleKind::NoConnect => {
                let mut report = project.empty_no_connect_report(revision);
                for part in project.components.values() {
                    meter.visit().await;
                    if !part.no_connects.is_empty() {
                        for pin in part.definition.pins() {
                            meter.pin().await;
                            contacts.by_number.insert(pin.number.as_str(), observe(pin));
                        }
                        for (token, &expected) in &part.no_connects {
                            meter.visit().await;
                            let pin = contacts.by_number.get(token.as_str()).copied();
                            project.check_marker(part, index, &mut report, observe(token), expected, pin);
                        }
                        while !contacts.by_number.is_empty() {
                            meter.visit().await;
                            let _ = contacts.by_number.pop_first();
                        }
                    }
                    for pin in part.definition.pins() {
                        meter.pin().await;
                        project.check_unmarked_pin(part, index, &mut report, observe(pin));
                    }
                }
                contacts.wire_findings(project, &mut report, meter).await;
                RuleResult::NoConnectCheck(report)
            }
            RuleKind::Bus => {
                let mut report = buses::Report::default();
                for sheet in project.sheets.iter() {
                    meter.visit().await;
                    if !sheet.buses.is_empty() || !sheet.bus_entries.is_empty() {
                        observe(sheet.sheet_id);
                        let target = crate::SheetTarget { project: project.id(), sheet: sheet.sheet_id };
                        project.check_buses_sheet(target, &mut report);
                    }
                }
                RuleResult::BusCheck(report)
            }
            RuleKind::ConnectedPin => {
                let mut findings = Vec::new();
                let mut total_findings = 0;
                for part in project.components.values() {
                    meter.visit().await;
                    for pin in part.definition.pins() {
                        meter.pin().await;
                        connected_pin(project, part, observe(pin), index, &mut findings, &mut total_findings);
                    }
                }
                RuleResult::PinFindings(PinFindingsReport {
                    project: project.id(),
                    revision,
                    truncated: total_findings > findings.len(),
                    findings,
                    total_findings,
                })
            }
            RuleKind::NetNames => RuleResult::NetNames(net_names_work.evaluate(project, contacts, meter).await),
        };
        rules.push(RuleRun { rule: rule.id, title: rule.title, total_findings: result.total_findings(), truncated: result.truncated(), result });
    }
    let total_findings = rules.iter().map(|r| r.total_findings).sum();
    Report { project: project.id(), revision, rules, total_findings }
}

async fn evaluate(project: Arc<Project>, revision: u64, meter: Arc<Meter>) -> Option<Report> {
    // Keep project-sized indexes outside the interruptible future. Discarding its loop cursors
    // skips all remaining evaluation, but cannot bypass retirement of the entries already built.
    let mut index = no_connect::PinConnectivity::default();
    let mut contacts = Contacts::default();
    let mut net_names_work = net_names::NetNamesWork::default();
    let report = {
        let mut work = std::pin::pin!(collect(&project, revision, &meter, &mut contacts, &mut index, &mut net_names_work));
        poll_fn(|cx| if meter.discard.load(Ordering::Relaxed) { Poll::Ready(None) } else { work.as_mut().poll(cx).map(Some) }).await
    };
    meter.stage.store(2 + RULES.len(), Ordering::Relaxed);
    loop {
        meter.visit().await;
        if !(index.retire_one()
            || contacts.sheets.pop_first().is_some()
            || contacts.local.pop_first().is_some()
            || contacts.by_number.pop_first().is_some()
            || contacts.parent.pop_first().is_some()
            || contacts.size.pop_first().is_some()
            || contacts.shared.pop_first().is_some()
            || contacts.wired.pop_first().is_some()
            || contacts.named.pop_first().is_some()
            || contacts.bus_entry_ends.pop_first().is_some()
            || contacts.wire_ends.pop_first().is_some()
            || net_names_work.retire_one())
        {
            break;
        }
        observe(());
    }
    meter.stage.store(3 + RULES.len(), Ordering::Relaxed);
    if meter.discard.load(Ordering::Relaxed) { None } else { report }
}
