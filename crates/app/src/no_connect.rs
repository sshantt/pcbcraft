//! Pin- and wire-attached original schematic marks and the read-only ERC report dialog.
use crate::{Dialog, PcbApp, Selection, Tool, ViewInput, Workspace, editor_view::DocumentTarget, schematic_canvas::Camera};
use egui::{Painter, Pos2, Rect, Stroke, StrokeKind, Ui, vec2};
use pcbcraft_chrome::{Tokens, controls, shell, units};
use pcbcraft_engine::{
    CommandError, Project, Session, SheetTarget,
    erc::{self, net_names},
    no_connect::{Appearance, Attachment, Report, WireAppearance},
    schematic::{PartInstance, Point, Shape, Terminal},
};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// Outcome of one non-blocking editor poll of the in-flight ERC runner.
pub(super) enum ErcPoll {
    Idle,
    Running,
    Finished,
    Error(String),
}

/// Cancellable ERC execution off the interactive editor frame: desktop builds run a cooperative
/// background worker thread, while tests and WebAssembly step bounded batches deterministically.
#[derive(Default)]
pub(super) struct ErcRunner {
    pending: Option<erc_runner::Pending>,
    #[cfg(any(target_arch = "wasm32", test))]
    retiring: Option<erc_runner::Pending>,
    notice: Option<String>,
    #[cfg(test)]
    last_name_details_built: Option<usize>,
}

impl std::fmt::Debug for ErcRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErcRunner").field("busy", &self.pending.is_some()).field("notice", &self.notice).finish()
    }
}

impl ErcRunner {
    /// Whether an ERC run is currently in flight.
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Current stage progress while an ERC run is in flight, without blocking.
    pub(super) fn progress(&self) -> Option<erc::ErcProgress> {
        self.pending.as_ref().and_then(erc_runner::Pending::progress)
    }

    /// Notice left by the last cancellation or invalidation, if any.
    pub(super) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Clear any status notice (for example when closing the dialog or starting a fresh run).
    pub(super) fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// Detach the active run from publication. A desktop worker owns its indexes; the browser
    /// keeps at most one started job for cleanup. Pending replacements are not polled until it drains.
    fn discard(&mut self) -> bool {
        let Some(pending) = self.pending.take() else { return false };
        #[cfg(all(not(target_arch = "wasm32"), not(test)))]
        drop(pending);
        #[cfg(any(target_arch = "wasm32", test))]
        if self.retiring.is_none() {
            self.retiring = Some(pending.into_retirement());
        }
        true
    }

    /// Replace any in-flight check (cancelling the older one) with `job`.
    pub(super) fn start(&mut self, job: erc::ErcJob) -> Result<(), String> {
        self.discard();
        self.notice = None;
        #[cfg(test)]
        {
            self.last_name_details_built = None;
        }
        self.pending = Some(erc_runner::Pending::start(job)?);
        Ok(())
    }

    /// Cooperatively cancel any in-flight check without waiting for its worker or publishing.
    pub(super) fn cancel(&mut self, notice: impl Into<String>) {
        if self.discard() {
            self.notice = Some(notice.into());
        }
    }

    /// Advance or collect the active check. Stale or canceled runs are discarded without mutating
    /// the session's kept report; only a still-current opening and revision may publish.
    pub(super) fn poll(&mut self, session: &mut Session) -> ErcPoll {
        if self.pending.as_ref().is_some_and(|pending| !pending.source().is_current(session)) {
            self.cancel("Schematic changed; check canceled.");
            return ErcPoll::Finished;
        }
        #[cfg(any(target_arch = "wasm32", test))]
        if let Some(retiring) = self.retiring.as_mut() {
            if retiring.job.step(256) {
                self.retiring = None;
            }
            return ErcPoll::Running;
        }
        if self.pending.is_none() {
            return ErcPoll::Idle;
        }
        let outcome = match self.pending.as_mut().and_then(erc_runner::Pending::poll) {
            None => return ErcPoll::Running,
            Some(outcome) => outcome,
        };
        let Some(pending) = self.pending.take() else {
            return ErcPoll::Idle;
        };
        #[cfg(test)]
        let name_details_built = pending.job.name_details_built();
        match outcome {
            Ok(Some(report)) => match session.publish_erc(pending.source(), Arc::new(report)) {
                Ok(_) => {
                    self.notice = None;
                    #[cfg(test)]
                    {
                        self.last_name_details_built = Some(name_details_built);
                    }
                    ErcPoll::Finished
                }
                Err(CommandError::StaleRevision { .. }) => {
                    self.notice = Some("Schematic changed; check canceled.".into());
                    ErcPoll::Finished
                }
                Err(error) => {
                    let message = error.to_string();
                    self.notice = Some(message.clone());
                    ErcPoll::Error(message)
                }
            },
            Ok(None) => ErcPoll::Finished,
            Err(error) => {
                self.notice = Some(error.clone());
                ErcPoll::Error(error)
            }
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), not(test)))]
mod erc_runner {
    use pcbcraft_engine::erc;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    };

    pub(super) struct Pending {
        source: erc::ErcSource,
        cancel: Arc<AtomicBool>,
        progress: Arc<Mutex<erc::ErcProgress>>,
        result: Receiver<Option<erc::Report>>,
    }

    impl Pending {
        /// Spawn a cooperative background worker thread to step `job` until completion or cancel.
        pub(super) fn start(mut job: erc::ErcJob) -> Result<Self, String> {
            let source = job.source().clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let progress = Arc::new(Mutex::new(job.progress()));
            let (tx, result) = mpsc::sync_channel(1);
            let (stop, update) = (Arc::clone(&cancel), Arc::clone(&progress));
            std::thread::Builder::new()
                .name("pcbcraft-erc".to_owned())
                .spawn(move || {
                    let report = loop {
                        if stop.load(Ordering::Relaxed) {
                            break None;
                        }
                        let done = job.step(256);
                        if let Ok(mut slot) = update.lock() {
                            *slot = job.progress();
                        }
                        if done {
                            break (!stop.load(Ordering::Relaxed)).then(|| job.take_report()).flatten();
                        }
                    };
                    let _ = tx.try_send(report);
                })
                .map_err(|error| format!("Could not start electrical rules check: {error}"))?;
            Ok(Self { source, cancel, progress, result })
        }

        pub(super) fn source(&self) -> &erc::ErcSource {
            &self.source
        }

        pub(super) fn progress(&self) -> Option<erc::ErcProgress> {
            self.progress.try_lock().ok().map(|p| *p)
        }

        /// Non-blocking check for the desktop worker's completed report or disconnect error.
        pub(super) fn poll(&mut self) -> Option<Result<Option<erc::Report>, String>> {
            match self.result.try_recv() {
                Ok(report) => Some(Ok(report)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("Electrical rules check worker stopped before completing".into())),
            }
        }
    }

    impl Drop for Pending {
        fn drop(&mut self) {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(any(target_arch = "wasm32", test))]
mod erc_runner {
    use pcbcraft_engine::erc;

    pub(super) struct Pending {
        pub(super) job: erc::ErcJob,
    }

    impl Pending {
        pub(super) fn into_retirement(mut self) -> Self {
            self.job.discard();
            self
        }

        pub(super) fn start(job: erc::ErcJob) -> Result<Self, String> {
            Ok(Self { job })
        }

        pub(super) fn source(&self) -> &erc::ErcSource {
            self.job.source()
        }

        pub(super) fn progress(&self) -> Option<erc::ErcProgress> {
            Some(self.job.progress())
        }

        /// Advance one bounded 256-item batch on wasm/tests and return the report once done.
        pub(super) fn poll(&mut self) -> Option<Result<Option<erc::Report>, String>> {
            if self.job.step(256) { Some(Ok(self.job.take_report())) } else { None }
        }
    }
}

/// Cached labels and row offsets for one immutable ERC report so consecutive frames of the same
/// report reuse the prepared rows and sheet-name map without re-querying components or sheets.
#[derive(Debug)]
struct Rows {
    pins: Vec<Row>,
    names: Option<NetNameIndex>,
    sheets: HashMap<SheetTarget, String>,
}

impl Rows {
    /// Scan sheet names once; a visible placement cannot re-enumerate the project.
    fn new(report: &erc::Report, project: &Project) -> Self {
        let sheets: HashMap<_, _> = project.sheets().map(|sheet| (sheet.target, sheet.name.to_owned())).collect();
        #[cfg(test)]
        SHEET_WORK.set((SHEET_WORK.get().0 + sheets.len(), SHEET_WORK.get().1));
        Self {
            pins: report.no_connect().map_or_else(Vec::new, |no_connect| no_connect_rows(project, report, no_connect)),
            names: report.net_names().map(NetNameIndex::new),
            sheets,
        }
    }

    /// Resolve a visible placement with one lookup in the report's sheet-name map.
    fn sheet_name(&self, sheet: SheetTarget) -> &str {
        #[cfg(test)]
        SHEET_WORK.set((SHEET_WORK.get().0, SHEET_WORK.get().1 + 1));
        self.sheets.get(&sheet).map_or("Unknown sheet", String::as_str)
    }
}

/// The ERC dialog remembers the view that asked for it and the row cache for the current
/// report. Its findings are always the session's one ERC report, the same results MCP reads,
/// so the two cannot disagree.
#[derive(Debug)]
pub(super) struct Inspection {
    pub(super) source: ViewInput,
    rows: Option<(Arc<erc::Report>, Arc<Project>, Rows)>,
    #[cfg(test)]
    pub(super) row_builds: usize,
}

/// Bus findings shown in the ERC dialog before the no-connect rows.
const BUS_ROWS: usize = 20;

/// List the bus rule's findings as plain lines: severity, rule and the bus or entry. Their
/// positions and names stay in the shared report and in `schematic.inspect_buses`.
fn bus_findings(ui: &mut Ui, report: &pcbcraft_engine::buses::Report) {
    ui.label(shell::dim(format!("{} · Findings: {}", erc::BUS.title, report.total_findings)));
    for finding in report.findings.iter().take(BUS_ROWS) {
        let names = if finding.names.is_empty() { String::new() } else { format!(" ({})", finding.names.join(", ")) };
        ui.label(format!("{} · {} · {}{names}", finding.severity, finding.rule.replace('_', " "), finding.object));
    }
    if report.total_findings > BUS_ROWS {
        ui.label(shell::dim(format!("{} more bus findings", report.total_findings - BUS_ROWS)));
    }
}

impl Inspection {
    pub(super) fn new(source: ViewInput) -> Self {
        Self {
            source,
            rows: None,
            #[cfg(test)]
            row_builds: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn has_cached_rows(&self) -> bool {
        self.rows.is_some()
    }

    /// Keep a report-specific projection of the visible lists; reruns at the same revision
    /// still get a fresh cache, keyed by report and project snapshot identity.
    fn rows(&mut self, report: Option<&Arc<erc::Report>>, project: Option<Arc<Project>>) -> Option<&Rows> {
        let Some((report, project)) = report.zip(project) else {
            self.rows = None;
            return None;
        };
        if !self.rows.as_ref().is_some_and(|(previous, prev_project, _)| Arc::ptr_eq(previous, report) && Arc::ptr_eq(prev_project, &project)) {
            let built = Rows::new(report, &project);
            self.rows = Some((Arc::clone(report), project, built));
            #[cfg(test)]
            {
                self.row_builds += 1;
            }
        }
        self.rows.as_ref().map(|(_, _, rows)| rows)
    }
}

/// Report navigation carries a sheet-local selection, independently of which marker kind owns it.
#[derive(Clone, Debug)]
struct Navigation {
    sheet: SheetTarget,
    selection: Selection,
    at: Point,
}

impl From<&Appearance> for Navigation {
    fn from(at: &Appearance) -> Self {
        Self { sheet: at.sheet, selection: Selection::one_symbol(at.symbol.clone()), at: at.at }
    }
}

impl From<&WireAppearance> for Navigation {
    fn from(at: &WireAppearance) -> Self {
        Self { sheet: at.sheet, selection: Selection::one_wire(at.wire.clone()), at: at.at }
    }
}

impl From<&net_names::Placement> for Navigation {
    /// Select the label, or the power symbol, that carries the name.
    fn from(at: &net_names::Placement) -> Self {
        let selection = match at.source {
            net_names::Source::Power => Selection::one_symbol(at.object.clone()),
            net_names::Source::Local | net_names::Source::Global => Selection { net_labels: [at.object.clone()].into(), ..Selection::default() },
        };
        Self { sheet: at.sheet, selection, at: at.at }
    }
}

/// One bounded display row uses the same stable target for navigation and removal.
#[derive(Debug)]
struct Row {
    target: Attachment,
    label: String,
    positions: Vec<Navigation>,
    issue: Option<&'static str>,
}

/// Net-name findings have a heading and one read-only navigation row per retained placement.
enum NetNameRow<'a> {
    Finding(&'a net_names::Finding),
    Placement { usage: &'a net_names::NameUse, index: usize, at: &'a net_names::Placement },
}

/// One span per heading or nonempty name, not one entry per placement. Visible rows
/// can jump to any offset without visiting the preceding findings or placements.
#[derive(Debug)]
struct NetNameIndex {
    spans: Vec<NetNameSpan>,
    len: usize,
}

#[derive(Debug)]
struct NetNameSpan {
    start: usize,
    finding: usize,
    name: Option<usize>,
}

impl NetNameIndex {
    /// Index only retained details; omitted placements have no navigation row.
    fn new(report: &net_names::Report) -> Self {
        let mut spans = Vec::new();
        let mut len = 0;
        for (finding, details) in report.findings.iter().enumerate() {
            spans.push(NetNameSpan { start: len, finding, name: None });
            len += 1;
            for (name, usage) in details.names.iter().enumerate().filter(|(_, usage)| !usage.placements.is_empty()) {
                spans.push(NetNameSpan { start: len, finding, name: Some(name) });
                len += usage.placements.len();
            }
        }
        Self { spans, len }
    }

    /// Find the last span starting at or before the requested row; count probes in scale tests.
    fn span(&self, row: usize, mut probe: impl FnMut()) -> Option<&NetNameSpan> {
        if row >= self.len {
            return None;
        }
        let after = self.spans.partition_point(|span| {
            probe();
            span.start <= row
        });
        self.spans.get(after.checked_sub(1)?)
    }

    /// Binary-search the span and address its placement directly.
    fn row<'a>(&self, report: &'a net_names::Report, row: usize) -> Option<NetNameRow<'a>> {
        let span = self.span(row, || {})?;
        let finding = &report.findings[span.finding];
        Some(match span.name {
            None => NetNameRow::Finding(finding),
            Some(name) => {
                let usage = &finding.names[name];
                let index = row - span.start;
                NetNameRow::Placement { usage, index, at: &usage.placements[index] }
            }
        })
    }
}

/// A geometric hit carries a stable authored address and the exact snapped placement point.
pub(super) struct Pick {
    pub(super) target: Attachment,
    pub(super) at: Point,
}

/// Find a pin by its endpoint or actual drawn lead. Nearby endpoints win over lead hits;
/// selection breaks coincident-symbol ties without treating a body or label as a terminal.
pub(super) fn pin_at(project: &Project, camera: &Camera, rect: Rect, pointer: Pos2, selected: &Selection) -> Option<Terminal> {
    project
        .symbols()
        .iter()
        .flat_map(|symbol| {
            let unselected = !selected.symbols.contains(&symbol.id());
            symbol.terminals().into_iter().zip(symbol.pins()).enumerate().filter_map(move |(index, (terminal, at))| {
                let distance = camera.screen(at, rect).distance(pointer);
                let pin = &symbol.unit_definition().pins()[index];
                let screen = |point: Point| {
                    let (x, y) = pcbcraft_engine::schematic::place(point.x_nm, point.y_nm, symbol.turns(), symbol.is_mirrored());
                    camera.screen(Point { x_nm: symbol.position.x_nm + x, y_nm: symbol.position.y_nm + y }, rect)
                };
                let lead_hit = |a: Point, b: Point| {
                    if a != pin.offset && b != pin.offset {
                        return false;
                    }
                    let a = screen(a);
                    let b = screen(b);
                    let delta = b - a;
                    let t = ((pointer - a).dot(delta) / delta.length_sq().max(0.001)).clamp(0., 1.);
                    (a + delta * t).distance(pointer) <= 7.
                };
                let lead = pin.appearance.as_ref().is_some_and(|appearance| lead_hit(pin.offset, appearance.end(pin.offset)))
                    || symbol.unit_definition().drawing.iter().any(|shape| match shape {
                        Shape::Line(a, b) => lead_hit(*a, *b),
                        Shape::Polyline(points) => points.windows(2).any(|p| lead_hit(p[0], p[1])),
                        Shape::Graphic(graphic) => graphic.paths().iter().any(|path| path.windows(2).any(|p| lead_hit(p[0], p[1]))),
                        _ => false,
                    });
                (distance <= 12. || lead).then_some((distance > 12., unselected, distance, terminal))
            })
        })
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.total_cmp(&b.2)).then_with(|| a.3.cmp(&b.3)))
        .map(|(_, _, _, terminal)| terminal)
}

/// Snap to a pin lead or a dangling wire end, preferring the closest endpoint when both are
/// nearby. The preview and click share this result; wire interiors cannot author a free flag.
pub(super) fn target_at(project: &Project, camera: &Camera, rect: Rect, pointer: Pos2, selected: &Selection) -> Option<Pick> {
    let pin = pin_at(project, camera, rect, pointer, selected)
        .and_then(|pin| Some(Pick { target: Attachment::Pin(project.no_connect_target(pin)?), at: project.terminal_position(pin)? }));
    let wire = project
        .wire_end_targets()
        .chain(project.wire_end_marks().map(|(target, at, _)| (target, at)))
        .filter_map(|(target, at)| {
            let distance = camera.screen(at, rect).distance(pointer);
            (distance <= 12.).then_some((distance, Pick { target: Attachment::WireEnd(target), at }))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0));
    match (pin, wire) {
        (Some(pin), Some((distance, wire))) if distance < camera.screen(pin.at, rect).distance(pointer) => Some(wire),
        (Some(pin), _) => Some(pin),
        (_, Some((_, wire))) => Some(wire),
        _ => None,
    }
}

/// Draw the original attachment-centered cross independently of symbol body geometry and fields.
fn cross(painter: &Painter, center: Pos2, step: f32, color: egui::Color32) {
    let radius = radius(step);
    for direction in [-1., 1.] {
        let offset = vec2(radius, direction * radius);
        painter.line_segment([center - offset, center + offset], Stroke::new(2., color));
    }
}

/// The same extent drives painting, picking and window selection at every zoom.
pub(super) fn radius(step: f32) -> f32 {
    (step * 0.5).clamp(5., 12.)
}

/// Select only an authored X, leaving empty pin tips and unmarked ends to the wire tool.
pub(super) fn marker_at(project: &Project, camera: &Camera, rect: Rect, pointer: Pos2) -> Option<Attachment> {
    project
        .no_connect_appearances()
        .filter_map(|(target, at)| {
            let delta = pointer - camera.screen(at, rect);
            let extent = radius(camera.unit_step());
            let on_stroke = delta.x.abs().max(delta.y.abs()) <= extent + 3. && (delta.x.abs() - delta.y.abs()).abs() <= 4.;
            on_stroke.then_some((delta.length_sq(), target))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, target)| target)
}

/// Outline selected X geometry without selecting or recoloring its electrical owner.
fn selection_outline(painter: &Painter, center: Pos2, step: f32, ink: egui::Color32) {
    painter.rect_stroke(
        Rect::from_center_size(center, vec2(2. * radius(step) + 6., 2. * radius(step) + 6.)),
        0,
        Stroke::new(1.5, ink),
        StrokeKind::Outside,
    );
}

/// Paint only authored markers on this projection, resolving coordinates from current
/// terminal and endpoint geometry. Connected flags stay visible in error ink instead of hiding the wire.
/// The connectivity projection retains logical aliases wired on another sheet, so repeated
/// appearances of the same pin share their conflict color.
pub(super) fn paint(ui: &mut Ui, painter: &Painter, project: &Project, camera: &Camera, rect: Rect, selected: &Selection, highlighted: &Selection) {
    for symbol in project.symbols() {
        let Some(part) = project.component(symbol).filter(|part| !part.no_connects.is_empty()) else { continue };
        for (index, (terminal, at)) in symbol.terminals().into_iter().zip(symbol.pins()).enumerate() {
            let Some(expected) = part.no_connects.get(terminal.number()) else { continue };
            let center = camera.screen(at, rect);
            if !rect.contains(center) {
                continue;
            }
            let connected = project.connectivity().net_index_for(terminal).is_some();
            let incompatible = symbol.unit_definition().pins().get(index).is_some_and(|pin| project.effective_pin(part, pin).1 != *expected);
            cross(
                painter,
                center,
                camera.unit_step(),
                if connected || incompatible { Tokens::drawing().error } else { Tokens::drawing().schematic_no_connect },
            );
            let target = Attachment::Pin(pcbcraft_engine::no_connect::Target { part: symbol.component_id(), terminal: terminal.number().into() });
            if selected.no_connects.contains(&target) {
                selection_outline(painter, center, camera.unit_step(), Tokens::drawing().accent);
            } else if highlighted.no_connects.contains(&target) {
                selection_outline(painter, center, camera.unit_step(), Tokens::drawing().schematic_highlight);
            }
            ui.interact(
                Rect::from_center_size(center, vec2(12., 12.)),
                ui.scope_id().with(("no_connect", symbol.id(), terminal.number())),
                egui::Sense::hover(),
            )
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Label, true, format!("No connect {} pin {}", project.reference(symbol), terminal.number()))
            });
        }
    }
    for (target, at, conflict) in project.wire_end_marks() {
        let center = camera.screen(at, rect);
        if !rect.contains(center) {
            continue;
        }
        cross(painter, center, camera.unit_step(), if conflict { Tokens::drawing().error } else { Tokens::drawing().schematic_no_connect });
        if selected.no_connects.contains(&Attachment::WireEnd(target.clone())) {
            selection_outline(painter, center, camera.unit_step(), Tokens::drawing().accent);
        } else if highlighted.no_connects.contains(&Attachment::WireEnd(target.clone())) {
            selection_outline(painter, center, camera.unit_step(), Tokens::drawing().schematic_highlight);
        }
        ui.interact(Rect::from_center_size(center, vec2(20., 20.)), ui.scope_id().with(("no_connect_end", &target.junction)), egui::Sense::hover())
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, "No connect wire end"));
    }
}

/// Replace the system arrow with the no-connect cursor at the pointer or its exact attachment target.
/// The cross center is the click point; moving the cursor never authors a detached marker.
pub(super) fn preview(painter: &Painter, project: &Project, camera: &Camera, rect: Rect, pointer: Pos2, selected: &Selection) -> Option<Attachment> {
    let target = target_at(project, camera, rect, pointer, selected);
    let center = target.as_ref().map_or(pointer, |pick| camera.screen(pick.at, rect));
    painter.ctx().set_cursor_icon(egui::CursorIcon::None);
    pcbcraft_chrome::cursor::no_connect(painter, center);
    target.map(|pick| pick.target)
}

/// Stable rule IDs are machine contracts; the report presents ordinary labels.
fn rule_label(rule: &str) -> &'static str {
    match rule {
        "no_connect_connected" => "Marked pin is connected",
        "no_connect_missing_target" => "No-connect target is missing",
        "no_connect_incompatible_terminal" => "Terminal type changed",
        "no_connect_pin_connected" => "No-connect pin is connected",
        "dangling_wire" => "Unterminated wire end",
        "no_connect_not_dangling" => "Marked wire end is connected",
        net_names::MULTIPLE_NAMES => "Net has more than one name",
        _ => "Unconnected pin",
    }
}

#[cfg(test)]
thread_local! {
    // (indexed sheet entries, visible-row lookups)
    static SHEET_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// Count component lookups performed while preparing ERC dialog rows.
    pub(super) static ERC_ROW_COMPONENT_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Read the sheet-index work counts from the actual dialog render path.
#[cfg(test)]
pub(super) fn sheet_work() -> (usize, usize) {
    SHEET_WORK.get()
}

/// Resolve a pin target's component reference through the snapshot's keyed component map
/// rather than linearly scanning all project components.
fn component_reference<'a>(project: &'a Project, part_id: &str) -> Option<&'a str> {
    #[cfg(test)]
    ERC_ROW_COMPONENT_LOOKUPS.set(ERC_ROW_COMPONENT_LOOKUPS.get() + 1);
    project.component_by_id(part_id).map(PartInstance::reference)
}

/// Merge pin, wire-end and other pin-rule report records without hiding any addressed finding.
fn no_connect_rows(project: &Project, erc_report: &erc::Report, report: &Report) -> Vec<Row> {
    let pin_row = |target: &pcbcraft_engine::no_connect::Target, appearances: &[Appearance], issue| {
        let name = component_reference(project, &target.part).unwrap_or(target.part.as_str());
        Row {
            target: Attachment::Pin(target.clone()),
            label: format!("{name} pin {}", target.terminal),
            positions: appearances.iter().map(Navigation::from).collect(),
            issue,
        }
    };
    let mut rows = report.findings.iter().map(|finding| pin_row(&finding.target, &finding.appearances, Some(finding.rule))).collect::<Vec<_>>();
    rows.extend(erc_report.pin_findings().map(|finding| pin_row(&finding.target, &finding.appearances, Some(finding.rule))));
    rows.extend(report.markers.iter().filter(|marker| marker.issues.is_empty()).map(|marker| pin_row(&marker.target, &marker.appearances, None)));
    rows.extend(report.wire_findings.iter().map(|finding| Row {
        target: Attachment::WireEnd(finding.target.clone()),
        label: "wire end".into(),
        positions: vec![Navigation::from(&finding.appearance)],
        issue: Some(finding.rule),
    }));
    rows.extend(report.wire_markers.iter().filter(|marker| marker.issues.is_empty()).map(|marker| Row {
        target: Attachment::WireEnd(marker.target.clone()),
        label: "wire end".into(),
        positions: vec![Navigation::from(&marker.appearance)],
        issue: None,
    }));
    rows
}

impl PcbApp {
    /// Draw the resolved name and rule, or a location with its own Show action. Neither edits the project.
    fn show_net_name_row(
        &self,
        ui: &mut Ui,
        rows: &Rows,
        row: NetNameRow<'_>,
        can_navigate: bool,
        revision: u64,
        row_index: usize,
    ) -> Option<Navigation> {
        match row {
            NetNameRow::Finding(finding) => {
                let label = format!("{} · net {}", rule_label(finding.rule), finding.net);
                let rule = match finding.resolution {
                    net_names::RESOLUTION => "UTF-8 bytewise smallest name",
                    rule => rule,
                };
                let resolution = format!("Resolved name: {} · Rule: {rule}", finding.resolved_name);
                ui.add(egui::Label::new(&label).truncate().show_tooltip_when_elided(false)).on_hover_text(label);
                ui.add(egui::Label::new(&resolution).truncate().show_tooltip_when_elided(false)).on_hover_text(resolution);
                None
            }
            NetNameRow::Placement { usage, index, at } => {
                let sheet = rows.sheet_name(at.sheet);
                let unit = self.preferences.units;
                let x = units::readout(at.at.x_nm, unit);
                let y = units::readout(at.at.y_nm, unit);
                let location = format!("{} · {sheet} · ({x}, {y}) {}", usage.name, unit.symbol());
                ui.add(egui::Label::new(&location).truncate().show_tooltip_when_elided(false)).on_hover_text(location);
                let label = if usage.placements.len() == 1 { format!("Show {}", usage.name) } else { format!("Show {} ({})", usage.name, index + 1) };
                controls::named_button(ui, can_navigate, label, format!("erc_report:report:{revision}:row:{row_index}:show"))
                    .clicked()
                    .then(|| Navigation::from(at))
            }
        }
    }

    /// Arm repeated marking at current view authority, releasing prior selection and highlights.
    /// Escape/right-click cancels normally without changing authored state.
    pub(super) fn begin_no_connect(&mut self) {
        if self.views.active.workspace != Workspace::Schematic || self.views.active.input(&self.session).is_none() {
            return;
        }
        self.views.sync(&self.session);
        self.select(Selection::default());
        self.message = None;
        self.views.active.schematic.tool = Some(Tool::NoConnect { revision: self.session.revision() });
    }

    /// Use the shared revision-checked edit only with current sheet input. Successful placement
    /// releases prior selection and counterpart highlights; removal leaves other valid markers selected.
    pub(super) fn set_no_connect(&mut self, source: ViewInput, target: Attachment, marked: bool) {
        if self.views.view(source.view()).and_then(|view| view.sheet_input(&self.session)) != Some(source) {
            return;
        }
        let repeat = matches!(self.views.active.schematic.tool, Some(Tool::NoConnect { .. }));
        self.run(pcbcraft_engine::no_connect::SET, &json!({"target":target,"marked":marked,"expected_revision":source.revision}));
        if marked && self.message.is_none() {
            self.select(Selection::default());
        }
        if repeat && self.message.is_none() {
            self.views.active.schematic.tool = Some(Tool::NoConnect { revision: self.session.revision() });
        }
    }

    /// Whether an interactive ERC job is currently running.
    #[cfg(test)]
    pub(crate) fn erc_pending(&self) -> bool {
        self.erc_runner.busy()
    }

    /// Number of retained net-name conflict detail payloads constructed by the last completed run.
    #[cfg(test)]
    pub(crate) fn erc_last_name_details_built(&self) -> Option<usize> {
        self.erc_runner.last_name_details_built
    }

    /// Validate scope and parameters and start a cancellable ERC job without blocking the frame.
    fn start_erc_run(&mut self) -> bool {
        match self.session.prepare_erc(&json!({})) {
            Ok(job) => {
                self.message = None;
                match self.erc_runner.start(job) {
                    Ok(()) => true,
                    Err(error) => {
                        self.message = Some(error);
                        false
                    }
                }
            }
            Err(error) => {
                self.message = Some(error.to_string());
                false
            }
        }
    }

    /// Poll the in-flight ERC runner without blocking and request repaints while work continues.
    pub(super) fn poll_erc(&mut self, ctx: &egui::Context) {
        match self.erc_runner.poll(&mut self.session) {
            ErcPoll::Idle => {}
            ErcPoll::Running => {
                #[cfg(test)]
                ctx.request_repaint();
                #[cfg(not(test))]
                ctx.request_repaint_after(std::time::Duration::from_millis(8));
            }
            ErcPoll::Finished => ctx.request_repaint(),
            ErcPoll::Error(error) => {
                self.message = Some(error);
                ctx.request_repaint();
            }
        }
    }

    /// Start ERC off the interactive frame and open its report dialog. The run changes no
    /// project data, history or revision; once published, MCP's `schematic.erc_report` reads it.
    pub(super) fn run_erc(&mut self) {
        let Some(source) = self.views.active.input(&self.session) else { return };
        if self.start_erc_run() {
            self.dialog = Dialog::NoConnects(Box::new(Inspection::new(source)));
        }
    }

    /// Shared modal chrome shows the session's ERC report. Rows and wording follow only the
    /// report's status, as MCP's `schematic.erc_report` does: a report from an older revision
    /// shows no rows and asks for a rerun. Show, Remove marker and Run again require current
    /// sheet input, preferring the source, then the active view, then another open schematic.
    /// The report stays visible even with no sheet input. Navigation focuses the target host; nothing here
    /// edits the document except the explicit Remove marker action, an ordinary revision-checked edit.
    pub(super) fn no_connect_dialog(&mut self, ctx: &egui::Context, mut inspection: Box<Inspection>) {
        let input = self
            .views
            .view(inspection.source.view())
            .and_then(|view| view.sheet_input(&self.session))
            .or_else(|| self.views.active.sheet_input(&self.session))
            .or_else(|| self.views.hosts.values().find_map(|host| host.layout.find_view(&mut |id| self.views.view(id)?.sheet_input(&self.session))));
        if let Some(source) = input {
            inspection.source = source;
        }
        let busy = self.erc_runner.busy();
        let progress = self.erc_runner.progress();
        let notice = self.erc_runner.notice().map(str::to_owned);
        let ran = self.session.erc_report();
        let current = ran.as_ref().is_some_and(|(_, status)| *status == erc::Status::Current);
        let report_revision = ran.as_ref().map(|(ran, _)| ran.revision);
        let current_arc = ran.as_ref().filter(|_| current && !busy).map(|(report, _)| report);
        let current_report = current_arc.map(Arc::as_ref);
        let report = current_report.and_then(|report| report.no_connect());
        let names = current_report.and_then(|report| report.net_names());
        let cached = inspection.rows(current_arc, self.session.snapshot());
        let name_index = cached.and_then(|rows| rows.names.as_ref());
        let rows: &[Row] = cached.map_or(&[][..], |rows| rows.pins.as_slice());
        let (mut navigate, mut remove, mut close, mut rerun, mut cancel) = (None::<Navigation>, None::<Attachment>, false, false, false);
        let closing = shell::dialog_width(ctx, "erc_report", "Electrical rules check", 540., |ui| {
            if busy {
                if let Some(progress) = progress {
                    ui.label(shell::dim(format!("Checking revision {} · {}", progress.revision, progress.stage)));
                    controls::progress(ui, "erc_progress", progress.fraction());
                } else {
                    ui.label(shell::dim("Checking schematic…"));
                }
            } else {
                match (&ran, report) {
                    (Some((ran, _)), Some(report)) => {
                        ui.label(shell::dim(format!("Checked revision {}", ran.revision)));
                        ui.label(format!("No-connect markers: {} · Findings: {}", report.total_markers, ran.total_findings));
                        if let Some(names) = names {
                            ui.label(format!("{}: {}", erc::NET_NAMES.title, names.total_findings));
                        }
                        let buses = ran.bus().filter(|buses| buses.total_findings > 0);
                        if ran.total_findings == 0 && report.total_markers == 0 && buses.is_none() {
                            ui.label("No problems found.");
                        }
                        if let Some(buses) = buses {
                            bus_findings(ui, buses);
                        }
                    }
                    (Some((ran, _)), None) => {
                        ui.label(shell::dim("The schematic changed since this check. Run again to refresh."));
                        ui.label(shell::dim(format!("Checked revision {} · current revision {}", ran.revision, self.session.revision())));
                    }
                    (None, _) => {
                        ui.label(shell::dim("Not run"));
                    }
                }
                if let Some(notice) = &notice {
                    ui.label(shell::dim(notice));
                }
                if input.is_none() {
                    ui.label(shell::dim("Open a schematic view to navigate."));
                }
                if let (Some(erc_report), Some(report)) = (current_report, report)
                    && (report.truncated
                        || erc_report.rules.iter().any(|rule| rule.rule != erc::NET_NAMES.id && rule.rule != erc::BUS.id && rule.truncated))
                {
                    let shown_findings = report.findings.len() + report.wire_findings.len() + erc_report.pin_findings().count();
                    ui.label(format!("Showing {} marker records and {} findings.", report.markers.len() + report.wire_markers.len(), shown_findings));
                }
                if let Some(names) = names
                    && names.truncated
                {
                    ui.label(format!(
                        "Showing {} of {} net name findings; some names or placements are omitted.",
                        names.findings.len(),
                        names.total_findings
                    ));
                }
                let count = rows.len() + name_index.map_or(0, |index| index.len);
                let row_height = Tokens::get().control_height * 2. + Tokens::get().space_8;
                egui::ScrollArea::vertical().id_salt("no_connect_findings").max_height(420.).show_rows(ui, row_height, count, |ui, range| {
                    let revision = report_revision.unwrap_or_default();
                    let start = range.start.min(rows.len());
                    let end = range.end.min(rows.len());
                    for (index, Row { target, label, positions, issue }) in (start..end).zip(&rows[start..end]) {
                        ui.push_id(index, |ui| {
                            ui.set_min_height(row_height);
                            let text = format!("{label} · {}", issue.map_or("Intentionally unconnected", rule_label));
                            ui.add(egui::Label::new(&text).truncate().show_tooltip_when_elided(false)).on_hover_text(text);
                            ui.horizontal(|ui| {
                                let show = input.is_some() && !positions.is_empty();
                                if controls::named_button(ui, show, format!("Show {label}"), format!("erc_report:report:{revision}:row:{index}:show"))
                                    .clicked()
                                {
                                    navigate = positions.first().cloned();
                                }
                                if !matches!(issue, Some("unconnected_pin" | "dangling_wire" | "no_connect_pin_connected"))
                                    && controls::named_button(
                                        ui,
                                        input.is_some(),
                                        "Remove marker",
                                        format!("erc_report:report:{revision}:row:{index}:remove"),
                                    )
                                    .clicked()
                                {
                                    remove = Some(target.clone());
                                }
                            });
                        });
                    }
                    if let (Some(names), Some(name_index), Some(cached)) = (names, name_index, cached) {
                        for index in range.start.max(rows.len())..range.end {
                            let Some(row) = name_index.row(names, index - rows.len()) else { continue };
                            ui.push_id(index, |ui| {
                                ui.set_min_height(row_height);
                                if let Some(at) = self.show_net_name_row(ui, cached, row, input.is_some(), revision, index) {
                                    navigate = Some(at);
                                }
                            });
                        }
                    }
                });
            }
            ui.horizontal(|ui| {
                if busy {
                    cancel = controls::named_button(ui, true, "Cancel check", "erc_report:cancel").clicked();
                } else {
                    rerun = controls::named_button(ui, input.is_some(), "Run again", "erc_report:run_again").clicked();
                }
                close = controls::named_button(ui, true, "Close", crate::dialog_target!("no_connect_check", "close")).clicked();
            });
        });
        if cancel {
            self.erc_runner.cancel("Check canceled");
            self.dialog = Dialog::NoConnects(inspection);
            return;
        }
        if close || closing {
            self.erc_runner.cancel("Check canceled");
            self.erc_runner.clear_notice();
            return;
        }
        if !busy && rerun && input.is_some() {
            inspection.rows = None;
            if self.start_erc_run() {
                ctx.request_repaint();
            }
            self.dialog = Dialog::NoConnects(inspection);
            return;
        }
        if !busy
            && current
            && let (Some(source), Some(target)) = (input, remove)
        {
            self.set_no_connect(source, target, false);
            return;
        }
        if !busy
            && current
            && let (Some(source), Some(at)) = (input, navigate)
        {
            if let Some(id) = self.views.open_document(source.view(), DocumentTarget::Sheet(at.sheet), &self.session)
                && let Some(view) = self.views.view_mut(id)
            {
                view.schematic.selection = at.selection;
                view.camera.center_on(at.at);
                if let Some(host) = self.views.owner(id) {
                    ctx.send_viewport_cmd_to(crate::editor_windows::viewport(host), egui::ViewportCommand::Focus);
                }
            }
            return;
        }
        self.dialog = Dialog::NoConnects(inspection);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seeking to the last visible report page never enumerates its preceding placements.
    #[test]
    fn deep_net_name_scroll_seeks_without_walking_the_preceding_rows() {
        let mut session = pcbcraft_engine::Session::default();
        session.apply("project.new", &json!({})).unwrap();
        let sheet = session.project().unwrap().sheet_target();
        let placement =
            net_names::Placement { source: net_names::Source::Local, sheet, object: "net-label-1".into(), at: Point { x_nm: 0, y_nm: 0 } };
        let findings = (0..16)
            .map(|finding| net_names::Finding {
                key: finding.to_string(),
                rule: net_names::MULTIPLE_NAMES,
                severity: "warning",
                net: "A".into(),
                resolved_name: "A".into(),
                resolution: net_names::RESOLUTION,
                total_names: 64,
                names: (0..64)
                    .map(|name| net_names::NameUse { name: name.to_string(), placements: vec![placement.clone(); 16], total_placements: 16 })
                    .collect(),
            })
            .collect();
        let report = net_names::Report { findings, total_findings: 16, truncated: false };
        let index = NetNameIndex::new(&report);
        assert_eq!(index.len, 16_400);
        assert_eq!(index.spans.len(), 1_040);
        assert!(matches!(index.row(&report, 1_025), Some(NetNameRow::Finding(finding)) if finding.key == "1"));
        let mut probes = 0;
        assert_eq!(index.span(16_399, || probes += 1).unwrap().finding, 15);
        assert!(probes <= 12, "{probes} comparisons for one deep row");
        assert!(matches!(index.row(&report, 16_399), Some(NetNameRow::Placement { usage, index: 15, .. }) if usage.name == "63"));
        assert!(index.row(&report, 16_400).is_none());
    }
}
