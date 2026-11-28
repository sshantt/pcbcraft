//! Design rules check results for one board view: a floating card listing findings, canvas
//! markers, and a status summary. Running the check never edits the project.
use egui::{Rect, Ui};
pub(crate) mod jobs;
use pcbcraft_chrome::{properties, shell, units, workspace};
use pcbcraft_engine::{
    board::{
        drc::{CheckJob, CheckSource, Kind, LiveChecks, Report},
        view::BoardTarget,
    },
    schematic::Point,
};

/// The last check this view ran, with the revision and board it describes.
#[derive(Debug)]
struct Ran {
    source: CheckSource,
    outdated: bool,
    live: bool,
    report: Report,
}

/// Per-view DRC state: whether the card is open, the last result and the focused finding.
#[derive(Debug)]
pub(super) struct Drc {
    pub(super) open: bool,
    collapsed: bool,
    pub(super) rect: Rect,
    result: Option<Ran>,
    focus: Option<usize>,
    queue: jobs::Queue,
    generation: u64,
    waiting: bool,
    waiting_live: bool,
    live: bool,
    selected: LiveChecks,
    attempted_live: Option<(BoardTarget, u64)>,
    notice: Option<String>,
}

impl Default for Drc {
    /// A view starts with no result and the card closed.
    fn default() -> Self {
        Self {
            open: false,
            collapsed: false,
            rect: Rect::NOTHING,
            result: None,
            focus: None,
            queue: Default::default(),
            generation: 0,
            waiting: false,
            waiting_live: false,
            live: false,
            selected: LiveChecks { clearance: true, outline: true, courtyards: true },
            attempted_live: None,
            notice: None,
        }
    }
}

/// What a person did in the card this frame.
pub(super) enum Action {
    None,
    /// Center on a current finding and reveal its linked parts using the reported item IDs.
    Focus {
        at: Point,
        board: BoardTarget,
        index: usize,
    },
    Rerun,
}

/// A short human label for each finding kind.
fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::ZoneNetUnavailable => "Zone net unavailable",
        Kind::ZoneDisconnected => "Disconnected zone island",
        Kind::ZoneFillUnavailable => "Zone fill unavailable",
        Kind::NetClassConflict => "Conflicting net-class rules",
        Kind::ViaNetUnresolved => "Unresolved via net",
        Kind::UnsupportedNetClasses => "Unsupported net-class rules",
        Kind::UnsupportedGeometry => "Unsupported copper geometry",
        Kind::Short => "Short",
        Kind::Clearance => "Clearance",
        Kind::TrackWidth => "Track width",
        Kind::ViaDiameter => "Via diameter",
        Kind::ViaDrill => "Via drill",
        Kind::AnnularRing => "Annular ring",
        Kind::Unconnected => "Unconnected",
        Kind::NoOutline => "No outline",
        Kind::AmbiguousOutline => "Ambiguous outline",
        Kind::OutsideBoard => "Outside board",
        Kind::EdgeClearance => "Edge clearance",
        Kind::CourtyardOverlap => "Courtyard overlap",
    }
}

impl Drc {
    /// Pause live monitoring and capture a full, read-only check for the selected board.
    pub(super) fn run(&mut self, session: &pcbcraft_engine::Session, target: BoardTarget) -> Result<(), String> {
        let job = session.design_check_job(&serde_json::json!({"board":target.board})).map_err(|e| e.to_string())?;
        self.live = false;
        if self.result.as_ref().is_some_and(|ran| ran.live) {
            self.result = None;
        }
        self.submit(job, false);
        self.open = true;
        self.collapsed = false;
        Ok(())
    }

    /// Replace this view's pending work without publishing from a predecessor's generation.
    fn submit(&mut self, job: CheckJob, live: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.queue.submit(jobs::Request { id: self.generation, job });
        self.waiting = true;
        self.waiting_live = live;
        self.notice = None;
        self.focus = None;
    }

    /// Stop both the outstanding request and automatic live checks until opted in again.
    pub(super) fn cancel(&mut self) {
        self.configure_live(false, self.selected);
        self.abort();
    }

    /// Changing the monitor selection invalidates previous live results and job authority.
    fn configure_live(&mut self, enabled: bool, selected: LiveChecks) {
        if (self.live, self.selected) == (enabled, selected) {
            return;
        }
        self.live = enabled;
        self.selected = selected;
        self.attempted_live = None;
        if self.waiting_live || enabled {
            self.abort();
        }
        if self.result.as_ref().is_some_and(|ran| ran.live) || enabled {
            self.result = None;
            self.focus = None;
        }
        self.notice = None;
    }

    /// Invalidate this view's generation before signaling cooperative worker cancellation.
    fn abort(&mut self) {
        if self.waiting {
            self.generation = self.generation.wrapping_add(1);
            self.waiting = false;
            self.waiting_live = false;
            self.notice = Some("Check canceled".into());
            self.queue.cancel();
        }
    }

    /// Queue a selected live check once per board revision without blocking the editor.
    /// Only a current request for this view and board can publish a report.
    pub(super) fn poll(&mut self, session: &pcbcraft_engine::Session, target: Option<BoardTarget>) -> bool {
        if let Some(ran) = &mut self.result {
            ran.outdated = !ran.source.is_current(session);
        }
        if self.waiting && !self.queue.current(session, target) {
            self.abort();
            self.notice = Some("Board changed; check discarded".into());
        }
        if self.open
            && self.live
            && self.selected.any()
            && let Some(board) = target
            && self.attempted_live != Some((board, session.revision()))
        {
            self.attempted_live = Some((board, session.revision()));
            match session.live_design_check_job(board, self.selected) {
                Ok(job) => self.submit(job, true),
                Err(error) => self.notice = Some(error.to_string()),
            }
        }
        let completion = self.queue.poll();
        let changed = completion.is_some();
        if let Some(completion) = completion
            && completion.id == self.generation
        {
            self.waiting = false;
            let live = std::mem::take(&mut self.waiting_live);
            if Some(completion.source.target()) != target || !completion.source.is_current(session) {
                self.notice = Some("Board changed; check discarded".into());
            } else {
                match completion.report {
                    Ok(Some(report)) => {
                        self.result = Some(Ran { source: completion.source, outdated: false, live, report });
                        self.notice = None;
                    }
                    Ok(None) => self.notice = Some("Check canceled".into()),
                    Err(error) => self.notice = Some(error),
                }
            }
        }
        self.queue.busy() || changed
    }

    /// Whether Escape should cancel an outstanding check in the focused view.
    pub(super) fn pending(&self) -> bool {
        self.waiting
    }

    /// A status-bar summary: not run, clean, the finding count, or out of date after an edit.
    pub(super) fn status(&self, board: Option<BoardTarget>, revision: u64) -> String {
        if self.waiting {
            return "DRC checking…".into();
        }
        if let Some(notice) = &self.notice {
            return format!("DRC: {notice}");
        }
        match &self.result {
            Some(ran) if Some(ran.source.target()) == board => {
                let stale = if ran.source.revision() == revision && !ran.outdated { "" } else { " (out of date)" };
                let name = if ran.live { "Live DRC" } else { "DRC" };
                match ran.report.total {
                    0 if ran.live => format!("{name}: no selected findings{stale}"),
                    0 => format!("{name} clean{stale}"),
                    1 => format!("{name} 1 issue{stale}"),
                    total => format!("{name} {total} issues{stale}"),
                }
            }
            _ => "DRC not run".into(),
        }
    }

    /// Marker positions for this board while the card is open, with the focused finding
    /// flagged. A closed card draws no markers.
    pub(super) fn markers(&self, session: &pcbcraft_engine::Session, board: Option<BoardTarget>) -> Vec<(Point, bool)> {
        self.result
            .as_ref()
            .filter(|ran| self.open && !ran.outdated && Some(ran.source.target()) == board && ran.source.is_current(session))
            .map(|ran| ran.report.violations.iter().enumerate().map(|(index, violation)| (violation.at, self.focus == Some(index))).collect())
            .unwrap_or_default()
    }

    /// Borrow the current finding addresses by index, without allocating a copy on activation.
    pub(super) fn finding_items(&self, session: &pcbcraft_engine::Session, board: BoardTarget, index: usize) -> Option<&[String]> {
        let ran = self.result.as_ref()?;
        if ran.outdated || ran.source.target() != board || !ran.source.is_current(session) {
            return None;
        }
        Some(&ran.report.violations.get(index)?.items)
    }

    /// Float the results card inside `area`. Current findings can be focused; stale ones remain
    /// readable without navigating to obsolete objects. Run again requests a fresh check.
    pub(super) fn show(&mut self, ui: &Ui, area: Rect, revision: u64, unit: units::Unit) -> Action {
        if !self.open {
            self.rect = Rect::NOTHING;
            return Action::None;
        }
        let mut action = Action::None;
        let mut close = false;
        let width = if area.width() < 600. { area.width() } else { 300. };
        let (rect, collapse) = workspace::floating_card_width(ui, ui.scope_id().with("board_drc"), "DRC", area, self.collapsed, true, width, |ui| {
            properties::inspector_body(ui);
            ui.horizontal(|ui| {
                if self.waiting && pcbcraft_chrome::controls::button(ui, "Cancel check").clicked() {
                    self.cancel();
                }
                let caption = if self.live { "Run full check" } else { "Run again" };
                if pcbcraft_chrome::controls::button(ui, caption).clicked() {
                    action = Action::Rerun;
                }
                if pcbcraft_chrome::controls::button(ui, "Close").clicked() {
                    close = true;
                }
            });
            let mut live = self.live;
            let mut selected = self.selected;
            pcbcraft_chrome::controls::checkbox(ui, &mut live, "Live checks");
            if live {
                pcbcraft_chrome::controls::checkbox(ui, &mut selected.clearance, "Copper clearance");
                pcbcraft_chrome::controls::checkbox(ui, &mut selected.outline, "Board outline and edges");
                pcbcraft_chrome::controls::checkbox(ui, &mut selected.courtyards, "Courtyard overlap");
                ui.label(shell::dim("Other checks run only in a full check."));
                if !selected.any() {
                    ui.label(shell::dim("Select at least one live check."));
                }
            }
            self.configure_live(live, selected);
            if self.waiting {
                if let Some(progress) = self.queue.progress_for(self.generation) {
                    ui.label(progress.stage);
                    let fraction = progress.completed as f32 / progress.total.max(1) as f32;
                    pcbcraft_chrome::controls::progress(ui, "drc", fraction);
                }
            } else if let Some(notice) = &self.notice {
                ui.label(shell::dim(notice));
            }
            let Some(ran) = &self.result else {
                if !self.waiting && self.notice.is_none() {
                    ui.label(shell::dim("Not run"));
                }
                return;
            };
            let current = ran.source.revision() == revision && !ran.outdated;
            if !current {
                ui.label(shell::dim("The board changed since this check. Run again to refresh."));
            }
            ui.label(shell::dim(format!("Revision {}", ran.source.revision())));
            let report = &ran.report;
            if report.total == 0 {
                ui.label(if ran.live { "No findings in the selected checks." } else { "No problems found with the current rules." });
            } else {
                let summary: Vec<_> = report.counts.iter().map(|(kind, count)| format!("{count} {}", label(*kind).to_lowercase())).collect();
                ui.label(format!("{} issue{}: {}", report.total, if report.total == 1 { "" } else { "s" }, summary.join(", ")));
            }
            ui.label(shell::dim(format!(
                "Clearance {} · track ≥ {} · edge {} · ring ≥ {}",
                units::label(report.rules.clearance_nm, unit),
                units::label(report.rules.min_track_width_nm, unit),
                units::label(report.rules.edge_clearance_nm, unit),
                units::label(report.rules.min_annular_ring_nm, unit),
            )));
            egui::ScrollArea::vertical().id_salt("board_drc_list").max_height(320.).show(ui, |ui| {
                for (index, violation) in report.violations.iter().enumerate() {
                    let text = format!("{} · {}", label(violation.kind), violation.message);
                    if ui.add_enabled(current, egui::Button::selectable(self.focus == Some(index), text)).clicked() {
                        self.focus = Some(index);
                        action = Action::Focus { at: violation.at, board: ran.source.target(), index };
                    }
                }
                if report.violations.len() < report.total {
                    ui.label(shell::dim(format!("{} more not listed", report.total - report.violations.len())));
                }
            });
        });
        self.rect = rect;
        if collapse {
            self.collapsed = !self.collapsed;
        }
        if close {
            self.cancel();
            self.open = false;
            self.rect = Rect::NOTHING;
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcbcraft_engine::Session;
    use serde_json::json;
    /// Selected checks refresh after an edit; stale markers vanish before the next queue poll.
    #[test]
    fn live_markers_follow_selection_and_current_revision() -> Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::default();
        session.apply("project.new", &json!({"create_board":true}))?;
        let target = session.project().and_then(|project| project.board_target()).ok_or("missing board target")?;
        let layer = session
            .project()
            .and_then(|project| project.board_view(target))
            .ok_or("missing board view")?
            .layers()
            .into_iter()
            .find(|layer| layer.purpose == pcbcraft_engine::board::setup::LayerPurpose::Outline)
            .ok_or("missing outline layer")?
            .id;
        let outline = LiveChecks { clearance: false, outline: true, courtyards: false };
        let mut drc = Drc { open: true, ..Drc::default() };
        drc.configure_live(true, outline);
        for _ in 0..100 {
            drc.poll(&session, Some(target));
        }
        assert_eq!(drc.markers(&session, Some(target)).len(), 1);
        let generation = drc.generation;
        let p = |x_nm: i64, y_nm: i64| json!({"x_nm": x_nm, "y_nm": y_nm});
        session.apply(
            pcbcraft_engine::ADD_DRAWING,
            &json!({
                "layer": layer, "points": [p(0, 0), p(1_000_000, 0), p(1_000_000, 1_000_000), p(0, 1_000_000)],
                "closed": true, "expected_revision": session.revision()
            }),
        )?;
        assert!(drc.markers(&session, Some(target)).is_empty());
        for _ in 0..100 {
            drc.poll(&session, Some(target));
        }
        assert_ne!(drc.generation, generation);
        assert_eq!(drc.status(Some(target), session.revision()), "Live DRC: no selected findings");
        let generation = drc.generation;
        drc.poll(&session, Some(target));
        assert_eq!(drc.generation, generation, "idle frames must not rerun a live check");
        drc.configure_live(true, LiveChecks { outline: false, courtyards: true, ..outline });
        assert!(drc.markers(&session, Some(target)).is_empty());
        for _ in 0..100 {
            drc.poll(&session, Some(target));
        }
        assert_eq!(drc.status(Some(target), session.revision()), "Live DRC: no selected findings");
        drc.cancel();
        assert!(!drc.live);
        assert!(drc.result.is_none());
        Ok(())
    }

    /// Checks for separate views never share a completion generation or a report slot.
    #[test]
    fn independent_views_replacements_stale_edits_and_focus_cancellation() {
        let mut session = Session::default();
        session.apply("project.new", &json!({"create_board":true})).unwrap();
        let target = session.project().unwrap().board_target().unwrap();
        let snapshot = session.snapshot().unwrap();
        let mut first = Drc::default();
        let mut second = Drc::default();
        first.run(&session, target).unwrap();
        second.run(&session, target).unwrap();
        first.cancel();
        for _ in 0..100 {
            first.poll(&session, Some(target));
            second.poll(&session, Some(target));
        }
        assert!(first.result.is_none());
        assert!(second.result.is_some());
        first.run(&session, target).unwrap();
        first.run(&session, target).unwrap();
        for _ in 0..100 {
            first.poll(&session, Some(target));
        }
        assert!(first.result.is_some());
        assert!(!first.pending());
        first.run(&session, target).unwrap();
        session.open_snapshot(snapshot);
        for _ in 0..100 {
            first.poll(&session, Some(target));
        }
        assert!(!first.pending());
        assert!(first.result.as_ref().unwrap().outdated);
        assert!(first.markers(&session, Some(target)).is_empty());
        assert_eq!(first.notice.as_deref(), Some("Board changed; check discarded"));
    }
}
