//! The shared electrical rules check (ERC): a fixed rule registry and its on-demand report.
//!
//! A run evaluates every registered rule, in registry order, on one immutable project snapshot
//! and stamps the result with that project's identity and revision. Running never changes the
//! project, its history or its revision. The session keeps the latest run so the schematic
//! editor and MCP read the same results; once the project changes, that run is reported as
//! stale and only a new run produces current results. The first rule reuses the existing
//! no-connect evaluator ([`Project::check_no_connects`]) unchanged, so its finding keys and the
//! `schematic.check_no_connects` response stay as they were. Drafting rules (`off_grid` and
//! `outside_sheet`) run in the same registry without checking purely graphical elements.

pub mod drafting;

use crate::{
    CommandError, Project, Session, SheetTarget, no_connect,
    schematic::{ElectricalType, Point},
};
mod floating;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Run every registered rule on the current revision and keep the result as the session's report.
pub const RUN: &str = "schematic.run_erc";
/// Read the session's latest report and whether it still matches the current revision.
pub const REPORT: &str = "schematic.erc_report";

/// One registered rule: a stable machine identity, a display title and its evaluator.
pub struct Rule {
    /// Stable rule identity; never reused for a different check.
    pub id: &'static str,
    /// Plain label for reports and the editor.
    pub title: &'static str,
    kind: RuleKind,
}

#[derive(Clone, Copy)]
enum RuleKind {
    NoConnect,
    ConnectedPin,
    Floating(ObjectKind),
    Drafting(drafting::Check),
}

impl RuleKind {
    fn evaluate(self, project: &Project, revision: u64, connectivity: &no_connect::PinConnectivity) -> RuleResult {
        match self {
            Self::NoConnect => no_connect_rule(project, revision, connectivity),
            Self::ConnectedPin => no_connect_pin_connected_rule(project, revision, connectivity),
            Self::Floating(kind) => floating::synchronous(project, revision, kind),
            Self::Drafting(check) => drafting::synchronous(project, revision, check),
        }
    }
}

impl Rule {
    /// Evaluate only this rule on `project`, stamped with `revision`. Read-only.
    pub fn evaluate(&self, project: &Project, revision: u64) -> RuleResult {
        self.kind.evaluate(project, revision, &no_connect::PinConnectivity::collect(project))
    }
}

/// The no-connect rule. `schematic.check_no_connects` evaluates it alone through the registry.
pub const NO_CONNECT: Rule = Rule { id: "no_connect", title: "No-connect and unconnected pins", kind: RuleKind::NoConnect };

/// Pin of effective type `no_connect` connected to any net (wire, stub, label or direct contact).
pub const NO_CONNECT_PIN_CONNECTED: Rule = Rule { id: "no_connect_pin_connected", title: "Connected no-connect pins", kind: RuleKind::ConnectedPin };

/// Wire networks that never reach a symbol pin or an electrical interface.
pub const FLOATING_WIRE: Rule = Rule { id: "floating_wire", title: "Floating wires", kind: RuleKind::Floating(ObjectKind::Wire) };
/// Local and global labels without a physical contact on this sheet.
pub const FLOATING_NET_LABEL: Rule = Rule { id: "floating_net_label", title: "Floating net labels", kind: RuleKind::Floating(ObjectKind::NetLabel) };
/// Power terminals without a wire, non-power pin, label or sheet interface.
pub const FLOATING_POWER_OBJECT: Rule =
    Rule { id: "floating_power_object", title: "Floating power objects", kind: RuleKind::Floating(ObjectKind::PowerObject) };
/// Electrical objects off the 1.27 mm connection grid.
pub const OFF_GRID: Rule = Rule { id: "off_grid", title: "Off-grid electrical objects", kind: RuleKind::Drafting(drafting::Check::OffGrid) };
/// Electrical objects placed outside the sheet frame.
pub const OUTSIDE_SHEET: Rule =
    Rule { id: "outside_sheet", title: "Electrical objects outside sheet frame", kind: RuleKind::Drafting(drafting::Check::OutsideSheet) };

/// The registry, in evaluation and report order.
static RULES: &[Rule] = &[NO_CONNECT, NO_CONNECT_PIN_CONNECTED, FLOATING_WIRE, FLOATING_NET_LABEL, FLOATING_POWER_OBJECT, OFF_GRID, OUTSIDE_SHEET];

/// Every registered rule, in the order a run evaluates and reports them.
pub fn rules() -> &'static [Rule] {
    RULES
}

/// Reuse the existing focused evaluator; its report, keys and limits are unchanged.
fn no_connect_rule(project: &Project, revision: u64, connectivity: &no_connect::PinConnectivity) -> RuleResult {
    RuleResult::NoConnectCheck(project.check_no_connects_with(revision, connectivity))
}

/// Evaluate one part for `no_connect_pin_connected`, returning the pin checks performed.
fn no_connect_pin_connected_part(
    project: &Project,
    part: &crate::PartInstance,
    connectivity: &no_connect::PinConnectivity,
    findings: &mut Vec<no_connect::Finding>,
    total_findings: &mut usize,
) -> usize {
    let pins = part.definition.pins();
    for pin in pins {
        connected_pin(project, part, pin, connectivity, findings, total_findings);
    }
    pins.len()
}

fn connected_pin(
    project: &Project,
    part: &crate::PartInstance,
    pin: &crate::schematic::PinDefinition,
    connectivity: &no_connect::PinConnectivity,
    findings: &mut Vec<no_connect::Finding>,
    total_findings: &mut usize,
) {
    if project.effective_pin(part, pin).1 == ElectricalType::NoConnect && connectivity.connected(part.ordinal, &pin.number, true) {
        *total_findings += 1;
        if findings.len() < no_connect::MAX_FINDINGS {
            let target = no_connect::Target { part: part.id(), terminal: pin.number.clone() };
            findings.push(no_connect::Finding {
                key: format!("{}/{}/{}", NO_CONNECT_PIN_CONNECTED.id, target.part, target.terminal),
                rule: NO_CONNECT_PIN_CONNECTED.id,
                severity: "error",
                appearances: connectivity.appearances(project, part.ordinal, &pin.number),
                target,
            });
        }
    }
}

/// Report every placed pin whose effective electrical type is `no_connect` and that is connected
/// to any net. The selected alternate, if any, determines the type. An intentional no-connect
/// marker never suppresses this error.
fn no_connect_pin_connected_rule(project: &Project, revision: u64, connectivity: &no_connect::PinConnectivity) -> RuleResult {
    let mut findings = Vec::new();
    let mut total_findings = 0;
    for part in project.components.values() {
        no_connect_pin_connected_part(project, part, connectivity, &mut findings, &mut total_findings);
    }
    let truncated = total_findings > findings.len();
    RuleResult::PinFindings(PinFindingsReport { project: project.id(), revision, findings, total_findings, truncated })
}

/// The kind of schematic object addressed by an object-level ERC finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Wire,
    NetLabel,
    PowerObject,
}

/// A stable object key with the source sheet and editor reveal position.
#[derive(Clone, Debug, Serialize)]
pub struct ObjectFinding {
    pub key: String,
    pub rule: &'static str,
    pub severity: &'static str,
    pub object: String,
    pub kind: ObjectKind,
    pub sheet: SheetTarget,
    pub at: Point,
}

/// Bounded details and an exact count on one revision.
#[derive(Clone, Debug, Serialize)]
pub struct ObjectFindingsReport {
    pub project: uuid::Uuid,
    pub revision: u64,
    pub findings: Vec<ObjectFinding>,
    pub total_findings: usize,
    pub truncated: bool,
}

/// Bounded pin-addressed findings from a single ERC rule on one project snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct PinFindingsReport {
    pub project: uuid::Uuid,
    pub revision: u64,
    pub findings: Vec<no_connect::Finding>,
    pub total_findings: usize,
    pub truncated: bool,
}

/// The output of one rule, in that rule's existing result shape.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleResult {
    /// The no-connect evaluator's report, exactly as `schematic.check_no_connects` returns it.
    NoConnectCheck(no_connect::Report),
    /// Pin-addressed findings from a single ERC rule.
    PinFindings(PinFindingsReport),
    /// Object-addressed findings from a single ERC rule.
    ObjectFindings(ObjectFindingsReport),
    /// A drafting rule's report (`off_grid` or `outside_sheet`).
    DraftingCheck(drafting::Report),
}

impl RuleResult {
    /// Exact finding count for this rule, including findings beyond the detailed list.
    pub fn total_findings(&self) -> usize {
        match self {
            Self::NoConnectCheck(report) => report.total_findings,
            Self::PinFindings(report) => report.total_findings,
            Self::ObjectFindings(report) => report.total_findings,
            Self::DraftingCheck(report) => report.total_findings,
        }
    }

    /// Whether the detailed lists omit findings or markers that the totals count.
    pub fn truncated(&self) -> bool {
        match self {
            Self::NoConnectCheck(report) => report.truncated,
            Self::PinFindings(report) => report.truncated,
            Self::ObjectFindings(report) => report.truncated,
            Self::DraftingCheck(report) => report.truncated,
        }
    }

    /// This result as the no-connect report, when it is the no-connect rule's result.
    pub fn no_connect(&self) -> Option<&no_connect::Report> {
        match self {
            Self::NoConnectCheck(report) => Some(report),
            Self::PinFindings(_) | Self::ObjectFindings(_) | Self::DraftingCheck(_) => None,
        }
    }

    /// This result as a pin-findings report, when it comes from a pin-level rule.
    pub fn pin_findings(&self) -> Option<&PinFindingsReport> {
        match self {
            Self::PinFindings(report) => Some(report),
            Self::NoConnectCheck(_) | Self::ObjectFindings(_) | Self::DraftingCheck(_) => None,
        }
    }

    /// This result as an object-findings report, when it comes from an object-level rule.
    pub fn object_findings(&self) -> Option<&ObjectFindingsReport> {
        match self {
            Self::ObjectFindings(report) => Some(report),
            Self::NoConnectCheck(_) | Self::PinFindings(_) | Self::DraftingCheck(_) => None,
        }
    }

    /// This result as a drafting report, when it is a drafting rule's result.
    pub fn drafting(&self) -> Option<&drafting::Report> {
        match self {
            Self::DraftingCheck(report) => Some(report),
            Self::NoConnectCheck(_) | Self::PinFindings(_) | Self::ObjectFindings(_) => None,
        }
    }
}

/// One rule's entry in a report.
#[derive(Clone, Debug, Serialize)]
pub struct RuleRun {
    pub rule: &'static str,
    pub title: &'static str,
    pub total_findings: usize,
    pub truncated: bool,
    pub result: RuleResult,
}

/// One on-demand run over a single project snapshot. Two runs on the same revision serialize
/// to identical bytes: rules follow registry order and each rule orders its own findings.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub project: uuid::Uuid,
    pub revision: u64,
    pub rules: Vec<RuleRun>,
    pub total_findings: usize,
}

/// Whether a report describes the project as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The report ran on the current project and revision.
    Current,
    /// The project changed after the run; its findings must not be used until a rerun.
    Stale,
}

impl Report {
    /// Current only for the same project at the same revision. Session revisions never repeat,
    /// so a project edit, or an Undo or Redo of one, after the run always makes it stale.
    pub fn status(&self, project: uuid::Uuid, revision: u64) -> Status {
        if self.project == project && self.revision == revision { Status::Current } else { Status::Stale }
    }

    /// The no-connect rule's report, which the schematic findings list navigates.
    pub fn no_connect(&self) -> Option<&no_connect::Report> {
        self.rules.iter().find_map(|run| run.result.no_connect())
    }

    /// Every pin-addressed finding across all pin-findings rules, in registry order.
    pub fn pin_findings(&self) -> impl Iterator<Item = &no_connect::Finding> {
        self.rules.iter().filter_map(|run| run.result.pin_findings()).flat_map(|report| report.findings.iter())
    }

    /// The findings report for one registered pin-findings rule by its stable id.
    pub fn rule_pin_findings(&self, rule_id: &str) -> Option<&PinFindingsReport> {
        self.rules.iter().find(|run| run.rule == rule_id).and_then(|run| run.result.pin_findings())
    }

    /// Every object-addressed finding across all object-findings rules, in registry order.
    pub fn object_findings(&self) -> impl Iterator<Item = &ObjectFinding> {
        self.rules.iter().filter_map(|run| run.result.object_findings()).flat_map(|report| report.findings.iter())
    }

    /// The findings report for one registered object-findings rule by its stable id.
    pub fn rule_object_findings(&self, rule_id: &str) -> Option<&ObjectFindingsReport> {
        self.rules.iter().find(|run| run.rule == rule_id).and_then(|run| run.result.object_findings())
    }

    /// Whether any rule in this report omitted detailed items that its totals count.
    pub fn truncated(&self) -> bool {
        self.rules.iter().any(|run| run.truncated)
    }

    /// One drafting rule's report by rule ID (`off_grid` or `outside_sheet`).
    pub fn drafting(&self, rule_id: &str) -> Option<&drafting::Report> {
        self.rules.iter().find(|run| run.rule == rule_id).and_then(|run| run.result.drafting())
    }

    /// Every drafting finding across all drafting rules, in registry order.
    pub fn drafting_findings(&self) -> impl Iterator<Item = &drafting::Finding> {
        self.rules.iter().filter_map(|run| run.result.drafting()).flat_map(|report| report.findings.iter())
    }
}

/// Runtime authority for a deferred or background ERC run, independent of open views or boards.
#[derive(Clone, Debug)]
pub struct ErcSource {
    snapshot: Arc<Project>,
    session: Arc<()>,
    opening: u64,
    revision: u64,
}

impl ErcSource {
    /// Revision captured when the check started.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Reject a different session, project close/reopen, or any edit/Undo/Redo since capture.
    pub fn is_current(&self, session: &Session) -> bool {
        Arc::ptr_eq(&self.session, &session.clearance_identity)
            && self.opening == session.history_root_revision()
            && self.revision == session.revision()
            && session.snapshot().is_some_and(|p| Arc::ptr_eq(&p, &self.snapshot))
    }
}

/// Bounded progress snapshot for an in-flight ERC job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErcProgress {
    pub revision: u64,
    pub stage: &'static str,
    pub completed: usize,
    pub total: usize,
}

impl ErcProgress {
    /// Normalized completion fraction in `0.0..=1.0`.
    pub fn fraction(self) -> f32 {
        if self.total == 0 { 1.0 } else { (self.completed as f32 / self.total as f32).clamp(0.0, 1.0) }
    }
}

mod batch;
pub use batch::ErcJob;

/// Evaluate every registered rule on `project`, stamped with `revision`. Read-only.
pub fn run(project: &Project, revision: u64) -> Report {
    let connectivity = no_connect::PinConnectivity::collect(project);
    let rules = RULES
        .iter()
        .map(|rule| {
            let result = rule.kind.evaluate(project, revision, &connectivity);
            RuleRun { rule: rule.id, title: rule.title, total_findings: result.total_findings(), truncated: result.truncated(), result }
        })
        .collect::<Vec<_>>();
    let total_findings = rules.iter().map(|run| run.total_findings).sum();
    Report { project: project.id(), revision, rules, total_findings }
}

impl Session {
    /// Validate scope and parameters synchronously and capture an immutable snapshot job that
    /// can evaluate ERC off the editor thread without touching session state.
    pub fn prepare_erc(&self, params: &Value) -> Result<ErcJob, CommandError> {
        self.authorize_command(RUN)?;
        self.refuse_stale(RUN, params)?;
        self.validate_project_command(RUN, params)?;
        let snapshot = self.snapshot().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
        Ok(ErcJob::new(ErcSource {
            snapshot,
            session: self.clearance_identity.clone(),
            opening: self.history_root_revision(),
            revision: self.revision(),
        }))
    }

    /// Publish a completed ERC report atomically only if the captured opening and revision are
    /// still current. Stale or unauthorized sessions refuse without touching kept state.
    pub fn publish_erc(&mut self, source: &ErcSource, report: Arc<Report>) -> Result<Value, CommandError> {
        self.authorize_command(RUN)?;
        if !source.is_current(self) {
            return Err(CommandError::StaleRevision { current: self.revision() });
        }
        self.erc = Some(report);
        self.erc_reply()
    }

    /// The latest report of this project and its status against the current revision, if any.
    /// Opening, creating, importing or undoing into another project hides any other project's
    /// report as not run; edits to the same project keep its last run as stale.
    pub fn erc_report(&self) -> Option<(Arc<Report>, Status)> {
        let report = self.erc.clone()?;
        let project = self.project()?;
        if report.project != project.id() {
            return None;
        }
        let status = report.status(project.id(), self.revision());
        Some((report, status))
    }

    /// Run the registry on the current revision and keep the result. Changes no project state,
    /// history or revision; the caller has already checked scope and parameters.
    pub(crate) fn run_erc(&mut self) -> Result<(), CommandError> {
        let report = run(self.open_project()?, self.revision());
        self.erc = Some(Arc::new(report));
        Ok(())
    }

    /// Answer both ERC commands from the kept report. Only a current report carries findings;
    /// a stale one names the revision it ran on and the rerun command, and nothing else.
    pub(crate) fn erc_reply(&self) -> Result<Value, CommandError> {
        self.open_project()?;
        Ok(match self.erc_report() {
            None => json!({"revision": self.revision(), "status": "not_run", "rerun": RUN}),
            Some((report, Status::Stale)) => {
                json!({"revision": self.revision(), "status": Status::Stale, "report_revision": report.revision, "rerun": RUN})
            }
            Some((report, Status::Current)) => json!({"revision": self.revision(), "status": Status::Current, "erc_report": report}),
        })
    }
}

#[cfg(test)]
mod tests;
