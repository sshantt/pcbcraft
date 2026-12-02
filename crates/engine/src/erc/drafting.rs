//! Drafting ERC rules: electrical objects off the connection grid or outside the sheet frame.
//!
//! Only electrical objects are checked: placed symbols (and their pins), wire endpoints/junctions,
//! authored wire bends, net labels, hierarchical labels and sheet symbols. Purely graphical
//! items (symbol field text layouts, net-label text layouts, free sheet text notes, symbol body
//! strokes and sheet frame graphics) are never checked. Every finding is a warning addressed by
//! the object's stable ID, sheet and exact position.

use super::{
    RuleResult,
    batch::{Meter, pin_position},
};
use crate::{
    Project, SheetTarget,
    schematic::{GRID_NM, Point},
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    task::{Context, Poll, Waker},
};

/// Bound detailed findings independently of schematic object count, matching the no-connect rule.
const MAX_FINDINGS: usize = 256;

/// Which drafting check to evaluate.
#[derive(Clone, Copy)]
pub(super) enum Check {
    OffGrid,
    OutsideSheet,
}

/// Kind of electrical object reported by a drafting rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Symbol,
    Junction,
    Wire,
    NetLabel,
    HierarchicalLabel,
    SheetSymbol,
}

/// One drafting finding. Keys use `<rule>/<object>` so the same design state always yields
/// the same keys in the same order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub key: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub object_kind: ObjectKind,
    pub object: String,
    pub sheet: SheetTarget,
    pub at: Point,
}

/// Bounded report for one drafting rule (`off_grid` or `outside_sheet`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub project: uuid::Uuid,
    pub revision: u64,
    pub findings: Vec<Finding>,
    pub total_findings: usize,
    pub truncated: bool,
}

impl Report {
    fn new(project: uuid::Uuid, revision: u64) -> Self {
        Self { project, revision, findings: Vec::new(), total_findings: 0, truncated: false }
    }

    /// Count every finding while retaining a bounded detailed prefix for UI/MCP consumers.
    fn push(&mut self, rule: &'static str, object_kind: ObjectKind, object: impl FnOnce() -> String, sheet: SheetTarget, at: Point) {
        self.total_findings += 1;
        if self.findings.len() < MAX_FINDINGS {
            let object = object();
            self.findings.push(Finding { key: format!("{rule}/{object}"), rule, severity: "warning", object_kind, object, sheet, at });
        }
        self.truncated = self.total_findings > self.findings.len();
    }
}

/// Whether `point` lies on the 1.27 mm (`GRID_NM`) schematic connection grid.
fn on_grid(point: Point) -> bool {
    point.x_nm % GRID_NM == 0 && point.y_nm % GRID_NM == 0
}

/// Whether `point` lies inside (or on the edge of) the inclusive rectangle `[min, max]`.
fn inside_bounds(point: Point, [min, max]: [Point; 2]) -> bool {
    point.x_nm >= min.x_nm && point.x_nm <= max.x_nm && point.y_nm >= min.y_nm && point.y_nm <= max.y_nm
}

fn finish<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            return output;
        }
    }
}

/// Evaluate one drafting rule synchronously on `project`, matching the cooperative job byte-for-byte.
pub(super) fn synchronous(project: &Project, revision: u64, check: Check) -> RuleResult {
    let sheets = project.sheets.iter().enumerate().map(|(i, sheet)| (sheet.sheet_id, i)).collect();
    finish(evaluate(project, revision, check, &Meter::unlimited(), &sheets))
}

/// Cooperative evaluation of `off_grid` or `outside_sheet` across every sheet of `project`.
pub(super) async fn evaluate(project: &Project, revision: u64, check: Check, meter: &Meter, sheets: &BTreeMap<uuid::Uuid, usize>) -> RuleResult {
    let mut report = Report::new(project.id(), revision);
    let rule = match check {
        Check::OffGrid => super::OFF_GRID.id,
        Check::OutsideSheet => super::OUTSIDE_SHEET.id,
    };
    for sheet in project.sheets.iter() {
        meter.visit().await;
        let bounds = match check {
            Check::OffGrid => None,
            Check::OutsideSheet => {
                let Some(page) = sheet.page() else { continue };
                Some(page.frame_bounds())
            }
        };
        let ok = |point: Point| match bounds {
            None => on_grid(point),
            Some(bounds) => inside_bounds(point, bounds),
        };
        let target = SheetTarget { project: project.id(), sheet: sheet.sheet_id };

        // Sheet symbols are kept in ascending ordinal order.
        for symbol in sheet.symbols.iter() {
            meter.visit().await;
            let mut bad = (!ok(symbol.position)).then_some(symbol.position);
            if bad.is_none() {
                for pin in symbol.unit_definition().pins() {
                    meter.visit().await;
                    let at = pin_position(symbol, pin.offset);
                    if !ok(at) {
                        bad = Some(at);
                        break;
                    }
                }
            }
            if let Some(at) = bad {
                report.push(rule, ObjectKind::Symbol, || symbol.id(), target, at);
            }
        }

        // Junctions live in a BTreeMap keyed by ascending junction ID.
        for (&id, &at) in sheet.junctions.iter() {
            meter.visit().await;
            if !ok(at) {
                report.push(rule, ObjectKind::Junction, || format!("junction-{id}"), target, at);
            }
        }

        // Wires are kept in ascending ordinal order.
        for wire in sheet.wires.iter() {
            meter.visit().await;
            if let Some(bends) = wire.bends() {
                for &bend in bends {
                    meter.visit().await;
                    if !ok(bend) {
                        report.push(rule, ObjectKind::Wire, || wire.id(), target, bend);
                        break;
                    }
                }
            }
        }

        // Net labels (at most 256 per sheet): iterate in ascending ID order.
        let mut net_labels = sheet.net_labels.iter().collect::<Vec<_>>();
        net_labels.sort_by_key(|label| label.id);
        for label in net_labels {
            meter.visit().await;
            if !ok(label.at) {
                report.push(rule, ObjectKind::NetLabel, || label.object_id(), target, label.at);
            }
        }

        // Hierarchical labels (at most 64 per sheet): iterate in ascending ID order.
        let mut labels = sheet.labels.iter().collect::<Vec<_>>();
        labels.sort_by_key(|label| label.id);
        for label in labels {
            meter.visit().await;
            if !ok(label.at) {
                report.push(rule, ObjectKind::HierarchicalLabel, || format!("label-{}", label.id), target, label.at);
            }
        }

        // Sheet symbols (< 64 per sheet): iterate in ascending ID order using the sheet index.
        let mut subsheets = sheet.subsheets.iter().collect::<Vec<_>>();
        subsheets.sort_by_key(|block| block.id);
        for block in subsheets {
            meter.visit().await;
            let child = sheets.get(&block.child).map(|&ci| &project.sheets[ci]);
            let authored = block.size.unwrap_or(Point { x_nm: 16 * GRID_NM, y_nm: 10 * GRID_NM });
            let mut size = Point { x_nm: authored.x_nm.max(8 * GRID_NM), y_nm: authored.y_nm.max(6 * GRID_NM) };
            if let Some(child) = child {
                for label in child.labels.iter() {
                    meter.visit().await;
                    label.grow_parent_size(&mut size);
                }
            }
            let mut bad = (!ok(block.at)).then_some(block.at);
            if bad.is_none() && bounds.is_some() {
                let far = Point { x_nm: block.at.x_nm.saturating_add(size.x_nm), y_nm: block.at.y_nm.saturating_add(size.y_nm) };
                if !ok(far) {
                    bad = Some(far);
                }
            }
            if bad.is_none()
                && let Some(child) = child
            {
                for label in child.labels.iter() {
                    meter.visit().await;
                    let at = label.parent_appearance(block.at, size).at;
                    if !ok(at) {
                        bad = Some(at);
                        break;
                    }
                }
            }
            if let Some(at) = bad {
                report.push(rule, ObjectKind::SheetSymbol, || format!("sheet-symbol-{}", block.id), target, at);
            }
        }
    }
    RuleResult::DraftingCheck(report)
}

#[cfg(test)]
mod tests;
