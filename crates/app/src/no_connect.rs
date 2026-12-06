//! Pin- and wire-attached original schematic marks and the read-only ERC report dialog.
use crate::{Dialog, PcbApp, Selection, Tool, ViewInput, Workspace, editor_view::DocumentTarget, schematic_canvas::Camera};
use egui::{Painter, Pos2, Rect, Stroke, StrokeKind, Ui, vec2};
use pcbcraft_chrome::{Tokens, controls, shell};
use pcbcraft_engine::{
    CommandError, Project, Session, SheetTarget,
    erc::{
        self,
        drafting::{Finding as DraftingFinding, ObjectKind},
    },
    no_connect::{Appearance, Attachment, Report, WireAppearance},
    schematic::{PartInstance, Point, Shape, Terminal, WireEndpoint},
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
        match outcome {
            Ok(Some(report)) => match session.publish_erc(pending.source(), Arc::new(report)) {
                Ok(_) => {
                    self.notice = None;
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

/// Cached formatted rows for one immutable ERC report and project snapshot so consecutive frames
/// of the same report reuse the prepared rows without re-querying components or sheets.
struct CachedRows {
    report: Arc<erc::Report>,
    project: Option<Arc<Project>>,
    rows: Vec<Row>,
    shown_findings: usize,
}

impl std::fmt::Debug for CachedRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedRows").field("revision", &self.report.revision).field("rows", &self.rows.len()).finish()
    }
}

/// The ERC dialog remembers the view that asked for it and caches the formatted rows for the
/// current report snapshot. Its findings are always the session's one ERC report, the same
/// results MCP reads, so the two cannot disagree.
#[derive(Debug)]
pub(super) struct Inspection {
    pub(super) source: ViewInput,
    cached: Option<CachedRows>,
    #[cfg(test)]
    pub(super) row_builds: usize,
}

impl Inspection {
    pub(super) fn new(source: ViewInput) -> Self {
        Self {
            source,
            cached: None,
            #[cfg(test)]
            row_builds: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn has_cached_rows(&self) -> bool {
        self.cached.is_some()
    }
}

/// Report navigation carries a sheet-local selection, independently of which marker kind owns it.
#[derive(Clone, Debug)]
struct Navigation {
    sheet: pcbcraft_engine::SheetTarget,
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

impl From<&erc::ObjectFinding> for Navigation {
    fn from(finding: &erc::ObjectFinding) -> Self {
        let selection = match finding.kind {
            erc::ObjectKind::Wire => Selection::one_wire(finding.object.clone()),
            erc::ObjectKind::NetLabel => Selection { net_labels: [finding.object.clone()].into(), ..Selection::default() },
            erc::ObjectKind::PowerObject => Selection::one_symbol(finding.object.clone()),
        };
        Self { sheet: finding.sheet, selection, at: finding.at }
    }
}

/// One bounded display row uses the same stable target for navigation and removal.
#[derive(Debug)]
struct Row {
    target: Option<Attachment>,
    label: String,
    summary: String,
    positions: Vec<Navigation>,
    issue: Option<&'static str>,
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
                if connected || incompatible { Tokens::get().error } else { Tokens::get().schematic_no_connect },
            );
            let target = Attachment::Pin(pcbcraft_engine::no_connect::Target { part: symbol.component_id(), terminal: terminal.number().into() });
            if selected.no_connects.contains(&target) {
                selection_outline(painter, center, camera.unit_step(), Tokens::get().accent);
            } else if highlighted.no_connects.contains(&target) {
                selection_outline(painter, center, camera.unit_step(), Tokens::get().schematic_highlight);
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
        cross(painter, center, camera.unit_step(), if conflict { Tokens::get().error } else { Tokens::get().schematic_no_connect });
        if selected.no_connects.contains(&Attachment::WireEnd(target.clone())) {
            selection_outline(painter, center, camera.unit_step(), Tokens::get().accent);
        } else if highlighted.no_connects.contains(&Attachment::WireEnd(target.clone())) {
            selection_outline(painter, center, camera.unit_step(), Tokens::get().schematic_highlight);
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
        "floating_wire" => "Floating wire",
        "floating_net_label" => "Floating net label",
        "floating_power_object" => "Floating power object",
        "dangling_wire" => "Unterminated wire end",
        "no_connect_not_dangling" => "Marked wire end is connected",
        "off_grid" => "Off connection grid",
        "outside_sheet" => "Outside sheet frame",
        _ => "Unconnected pin",
    }
}

#[cfg(test)]
thread_local! {
    /// Count component lookups performed while preparing ERC dialog rows.
    pub(super) static ERC_ROW_COMPONENT_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Count sheet projections loaded while preparing ERC drafting rows.
    pub(super) static ERC_DRAFTING_SHEET_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Count per-sheet junction-to-wire index builds while preparing ERC drafting rows.
    pub(super) static ERC_DRAFTING_WIRE_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resolve a pin target's component reference through the snapshot's keyed component map
/// rather than linearly scanning all project components.
fn component_reference<'a>(project: &'a Project, part_id: &str) -> Option<&'a str> {
    #[cfg(test)]
    ERC_ROW_COMPONENT_LOOKUPS.set(ERC_ROW_COMPONENT_LOOKUPS.get() + 1);
    project.component_by_id(part_id).map(PartInstance::reference)
}

/// Per-sheet projection and lazy one-pass lookup tables built once per report revision.
struct DraftingSheet {
    project: Project,
    junction_wires: Option<HashMap<u64, String>>,
    label_names: Option<HashMap<u64, String>>,
    subsheet_names: Option<HashMap<u64, String>>,
}

impl DraftingSheet {
    /// Resolve a junction to its first incident wire, indexing this sheet once on first use.
    fn wire_at(&mut self, junction: u64) -> Option<&str> {
        self.junction_wires
            .get_or_insert_with(|| {
                #[cfg(test)]
                ERC_DRAFTING_WIRE_INDEX_BUILDS.set(ERC_DRAFTING_WIRE_INDEX_BUILDS.get() + 1);
                let mut index = HashMap::new();
                for wire in self.project.wires() {
                    for endpoint in wire.endpoints() {
                        if let WireEndpoint::Junction(id) = endpoint {
                            // Preserve the first incident wire in sheet order.
                            index.entry(id).or_insert_with(|| wire.id());
                        }
                    }
                }
                index
            })
            .get(&junction)
            .map(String::as_str)
    }

    /// Resolve a hierarchical label ID to its authored name, indexing this sheet once on first use.
    fn label_name(&mut self, id: u64) -> Option<&str> {
        self.label_names
            .get_or_insert_with(|| self.project.hierarchical_labels().iter().map(|label| (label.id, label.name.clone())).collect())
            .get(&id)
            .filter(|name| !name.is_empty())
            .map(String::as_str)
    }

    /// Resolve a sheet symbol ID to its child sheet's name, indexing this sheet once on first use.
    fn sheet_symbol_name(&mut self, id: u64) -> Option<&str> {
        self.subsheet_names
            .get_or_insert_with(|| self.project.sheet_symbols().iter().map(|block| (block.id, self.project.child_name(block).to_owned())).collect())
            .get(&id)
            .filter(|name| !name.is_empty())
            .map(String::as_str)
    }
}

/// Build one navigable row for an `off_grid` or `outside_sheet` drafting finding, reusing one
/// per-sheet projection and lazy one-pass indexes across all findings in the same report build.
fn drafting_row(project: Option<&Project>, sheets: &mut HashMap<SheetTarget, Option<DraftingSheet>>, finding: &DraftingFinding) -> Row {
    let sheet = match finding.object_kind {
        ObjectKind::Symbol | ObjectKind::Junction | ObjectKind::HierarchicalLabel | ObjectKind::SheetSymbol => sheets
            .entry(finding.sheet)
            .or_insert_with(|| {
                #[cfg(test)]
                ERC_DRAFTING_SHEET_LOADS.set(ERC_DRAFTING_SHEET_LOADS.get() + 1);
                project?.for_sheet(finding.sheet).map(|project| DraftingSheet {
                    project,
                    junction_wires: None,
                    label_names: None,
                    subsheet_names: None,
                })
            })
            .as_mut(),
        ObjectKind::Wire | ObjectKind::NetLabel => None,
    };
    let (label, selection) = match finding.object_kind {
        ObjectKind::Symbol => {
            let name = sheet
                .and_then(|sheet| sheet.project.symbol(&finding.object).map(|symbol| sheet.project.reference(symbol)))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| finding.object.clone());
            (name, Selection::one_symbol(finding.object.clone()))
        }
        ObjectKind::Junction => {
            let selection = sheet
                .and_then(|sheet| {
                    let id = finding.object.strip_prefix("junction-")?.parse().ok()?;
                    sheet.wire_at(id).map(|wire| Selection::one_wire(wire.to_owned()))
                })
                .unwrap_or_default();
            (finding.object.clone(), selection)
        }
        ObjectKind::Wire => (finding.object.clone(), Selection::one_wire(finding.object.clone())),
        ObjectKind::NetLabel => (finding.object.clone(), Selection { net_labels: [finding.object.clone()].into(), ..Selection::default() }),
        ObjectKind::HierarchicalLabel => {
            let name = sheet
                .and_then(|sheet| {
                    let id = finding.object.strip_prefix("label-")?.parse().ok()?;
                    sheet.label_name(id).map(str::to_owned)
                })
                .unwrap_or_else(|| finding.object.clone());
            (name, Selection::default())
        }
        ObjectKind::SheetSymbol => {
            let name = sheet
                .and_then(|sheet| {
                    let id = finding.object.strip_prefix("sheet-symbol-")?.parse().ok()?;
                    sheet.sheet_symbol_name(id).map(str::to_owned)
                })
                .unwrap_or_else(|| finding.object.clone());
            (name, Selection::default())
        }
    };
    let summary = format!("{label} · {}", rule_label(finding.rule));
    Row { target: None, label, summary, positions: vec![Navigation { sheet: finding.sheet, selection, at: finding.at }], issue: Some(finding.rule) }
}

impl PcbApp {
    /// Merge pin, wire-end and object-rule report records without hiding any addressed finding.
    fn no_connect_rows(&self, erc_report: &erc::Report, report: &Report) -> Vec<Row> {
        let project = self.session.project();
        let row_summary = |label: &str, issue: Option<&'static str>| format!("{label} · {}", issue.map_or("Intentionally unconnected", rule_label));
        let pin_row = |target: &pcbcraft_engine::no_connect::Target, appearances: &[Appearance], issue| {
            let name = project.and_then(|p| component_reference(p, &target.part)).unwrap_or(target.part.as_str());
            let label = format!("{name} pin {}", target.terminal);
            let summary = row_summary(&label, issue);
            Row {
                target: Some(Attachment::Pin(target.clone())),
                label,
                summary,
                positions: appearances.iter().map(Navigation::from).collect(),
                issue,
            }
        };
        let mut rows = report.findings.iter().map(|finding| pin_row(&finding.target, &finding.appearances, Some(finding.rule))).collect::<Vec<_>>();
        rows.extend(erc_report.pin_findings().map(|finding| pin_row(&finding.target, &finding.appearances, Some(finding.rule))));
        rows.extend(erc_report.object_findings().map(|finding| {
            let label = finding.object.clone();
            let summary = row_summary(&label, Some(finding.rule));
            Row { target: None, label, summary, positions: vec![Navigation::from(finding)], issue: Some(finding.rule) }
        }));
        rows.extend(report.markers.iter().filter(|marker| marker.issues.is_empty()).map(|marker| pin_row(&marker.target, &marker.appearances, None)));
        rows.extend(report.wire_findings.iter().map(|finding| {
            let label = "wire end".to_owned();
            let summary = row_summary(&label, Some(finding.rule));
            Row {
                target: Some(Attachment::WireEnd(finding.target.clone())),
                label,
                summary,
                positions: vec![Navigation::from(&finding.appearance)],
                issue: Some(finding.rule),
            }
        }));
        rows.extend(report.wire_markers.iter().filter(|marker| marker.issues.is_empty()).map(|marker| {
            let label = "wire end".to_owned();
            let summary = row_summary(&label, None);
            Row {
                target: Some(Attachment::WireEnd(marker.target.clone())),
                label,
                summary,
                positions: vec![Navigation::from(&marker.appearance)],
                issue: None,
            }
        }));
        let mut sheets = HashMap::new();
        rows.extend(erc_report.drafting_findings().map(|finding| drafting_row(project, &mut sheets, finding)));
        rows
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
        let current_report = ran.as_ref().filter(|_| current).map(|(report, _)| report.as_ref());
        let report = current_report.and_then(|report| report.no_connect());
        let snapshot = self.session.snapshot();
        let (rows, shown_findings): (&[Row], usize) = match (busy, ran.as_ref().filter(|_| current), report) {
            (false, Some((ran, _)), Some(report)) => {
                let reuse = inspection.cached.as_ref().is_some_and(|cached| {
                    Arc::ptr_eq(&cached.report, ran)
                        && match (&cached.project, &snapshot) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            (None, None) => true,
                            _ => false,
                        }
                });
                if !reuse {
                    let rows = self.no_connect_rows(ran, report);
                    let shown_findings = rows.iter().filter(|row| row.issue.is_some()).count();
                    inspection.cached = Some(CachedRows { report: Arc::clone(ran), project: snapshot.clone(), rows, shown_findings });
                    #[cfg(test)]
                    {
                        inspection.row_builds += 1;
                    }
                }
                inspection.cached.as_ref().map_or((&[][..], 0), |cached| (cached.rows.as_slice(), cached.shown_findings))
            }
            _ => {
                inspection.cached = None;
                (&[], 0)
            }
        };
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
                        if ran.total_findings == 0 && report.total_markers == 0 {
                            ui.label("No problems found.");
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
                    && erc_report.truncated()
                {
                    ui.label(format!("Showing {} marker records and {} findings.", report.markers.len() + report.wire_markers.len(), shown_findings));
                }
                let count = rows.len();
                let row_height = Tokens::get().control_height * 2. + Tokens::get().space_8;
                egui::ScrollArea::vertical().id_salt("no_connect_findings").max_height(420.).show_rows(ui, row_height, count, |ui, range| {
                    let revision = report_revision.unwrap_or_default();
                    for index in range {
                        let Some(Row { target, label, summary, positions, issue }) = rows.get(index) else { continue };
                        ui.add(egui::Label::new(summary.as_str()).truncate().show_tooltip_when_elided(false)).on_hover_text(summary.as_str());
                        ui.horizontal(|ui| {
                            let show = input.is_some() && !positions.is_empty();
                            if controls::named_button(ui, show, format!("Show {label}"), format!("erc_report:report:{revision}:row:{index}:show"))
                                .clicked()
                            {
                                navigate = positions.first().cloned();
                            }
                            if let Some(target) = target
                                && !matches!(issue, Some("unconnected_pin" | "dangling_wire" | "no_connect_pin_connected"))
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
            inspection.cached = None;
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
