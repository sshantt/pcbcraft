//! Resumable read-only checker work shared by native workers and browser frame budgets.
use super::{
    super::fill::{self, Diagnostics},
    *,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(clippy::unwrap_used, reason = "opt-in diagnostic fails on invalid fixture setup; preserve the matched measurement source")]
#[path = "release_board_checks.rs"]
mod release_board_checks;
use crate::board::{
    arc::geometry::ArcGeometry,
    pair_index::{PairStep, PairWalk},
    track::{Copper, CopperItems, IslandBuilder, lands_from_footprints},
};

pub use super::super::work::{Progress as CheckProgress, Source as CheckSource};

/// One captured read-only DRC. Dropping it cancels unfinished work without publishing a
/// partial report. Pair-heavy phases yield after a caller-supplied work budget.
pub struct CheckJob {
    source: CheckSource,
    phase: u8,
    lands: Vec<Land>,
    builder: Option<IslandBuilder>,
    arcs: Vec<ArcGeometry>,
    copper: Copper,
    members: Vec<Vec<usize>>,
    geometry: Option<BoardGeometry>,
    class_rules: Option<super::super::class_rules::Context>,
    clearance_walk: Option<PairWalk>,
    cursor: (usize, usize),
    work: usize,
    found: Findings,
    courtyards: Vec<super::courtyard::Courtyard>,
    report: Option<Report>,
    canceled: Arc<AtomicBool>,
    zone_worker: Option<fill::FillJob>,
    zone_problems: Option<Vec<fill::Problem>>,
    zone_fill: Option<Arc<fill::Fill>>,
    zone_diagnostics: Option<Diagnostics>,
}

impl Session {
    /// Validate board/rules and capture an immutable checker job without geometry work,
    /// project serialization, authored changes or an undo entry.
    pub fn design_check_job(&self, params: &Value) -> Result<CheckJob, CommandError> {
        self.validate_project_command(CHECK_DESIGN, params)?;
        let (view, effective) = self.design_check_inputs(params)?;
        let target = view.target;
        let zone_worker = if view.zones().is_empty() || !view.zone_fill_enabled() { None } else { Some(self.prepare_zone_fill(target, false)?) };
        let canceled = zone_worker.as_ref().map_or_else(Arc::default, fill::FillJob::cancellation);
        let snapshot = self.snapshot().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
        Ok(CheckJob {
            source: CheckSource {
                fill_authority: snapshot.fill_authority(),
                snapshot,
                session: self.clearance_identity.clone(),
                opening: self.history_root_revision(),
                revision: self.revision(),
                target,
                effective,
            },
            phase: 0,
            lands: Vec::new(),
            builder: None,
            arcs: Vec::new(),
            copper: Copper::default(),
            members: Vec::new(),
            geometry: None,
            class_rules: None,
            clearance_walk: None,
            cursor: (0, 1),
            work: 0,
            found: Findings::default(),
            courtyards: Vec::new(),
            report: None,
            canceled,
            zone_worker,
            zone_problems: None,
            zone_fill: None,
            zone_diagnostics: None,
        })
    }
}

impl CheckJob {
    /// Capture analytic zone checking for an isolated browser worker. Remaining checker
    /// phases continue incrementally after this result, without any foreground kernel call.
    pub fn browser_zone_request(&mut self) -> Option<Result<String, String>> {
        self.zone_worker.as_mut().map(|job| job.worker_request_with_diagnostics(Some(self.source.effective.values)))
    }

    /// Retain validated same-source material and diagnostics before resuming checking. A
    /// calculation refusal becomes an unavailable-zone finding; malformed or stale input fails.
    pub fn accept_browser_zones(&mut self, response: &str) -> Result<(), String> {
        let job = self.zone_worker.as_mut().ok_or("No isolated checker zone work was requested.")?;
        let (fill, problems) = job.accept_worker_diagnostics(response)?;
        self.zone_fill = fill;
        self.zone_problems = Some(problems);
        Ok(())
    }

    /// Captured source authority; a host must additionally validate its view/request generation.
    pub fn source(&self) -> &CheckSource {
        &self.source
    }
    /// The host and any in-flight fill or shape calculation observe this same flag.
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        self.canceled.clone()
    }
    /// Stage-local progress, available without waiting on worker completion.
    pub fn progress(&self) -> CheckProgress {
        if self.phase == 4 {
            if let Some(job) = &self.zone_worker
                && self.zone_problems.is_none()
            {
                return job.progress();
            }
            if let Some(diagnostics) = &self.zone_diagnostics {
                // Adaptive window and scrap work has no known total.
                let (stage, completed) = diagnostics.window_progress().map_or(("Checking zone copper", 0), |n| ("Checking zone width windows", n));
                return CheckProgress { stage, completed, total: 0 };
            }
        }
        let stage = [
            "Preparing board",
            "Copper contacts",
            "Pad contacts",
            "Resolving nets",
            "Dimensions and shorts",
            "Copper clearance",
            "Unrouted connections",
            "Board outline",
            "Courtyards",
            "Finishing report",
            "Complete",
        ];
        let count = self.geometry.as_ref().map_or_else(
            || {
                self.lands.len()
                    + self.source.snapshot.board.tracks.len()
                    + self.source.snapshot.board.vias.len()
                    + self.source.snapshot.board.arcs.len()
            },
            |g| g.items.len(),
        );
        let total = match self.phase {
            0 => self.source.snapshot.board.footprints.len(),
            1 => count.saturating_mul(count.saturating_sub(1)) / 2,
            2 => self.lands.len().saturating_mul(self.lands.len().saturating_sub(1)) / 2,
            5 => count.saturating_mul(count.saturating_sub(1)) / 2,
            7 => count,
            8 => self.courtyards.len().saturating_mul(self.courtyards.len().saturating_sub(1)) / 2,
            _ => 1,
        };
        CheckProgress { stage: stage[self.phase as usize], completed: self.work.min(total), total }
    }
    /// Advance at most `budget` pair/outline or zone diagnostic units, yielding at phase
    /// boundaries. Footprint projection uses ranges of at most 32 placements. A single
    /// kernel call cannot be interrupted, but zone work samples cancellation between calls.
    /// A zero budget does no work. Completion returns no partial findings; take the report once.
    pub fn step(&mut self, budget: usize) -> bool {
        self.step_reporting(budget, &mut |_| {})
    }

    /// Advance at most `budget` units while reporting intermediate zone fill and zone
    /// diagnostic progress during the batch. Canceled work emits no completion report.
    pub fn step_reporting(&mut self, budget: usize, report: &mut dyn FnMut(CheckProgress)) -> bool {
        let done = self.step_inner(budget, report);
        if !self.canceled.load(Ordering::Acquire) {
            report(self.progress());
        }
        done
    }

    fn step_inner(&mut self, budget: usize, report: &mut dyn FnMut(CheckProgress)) -> bool {
        if self.canceled.load(Ordering::Acquire) {
            self.phase = 10;
            self.report = None;
            return true;
        }
        if self.phase == 10 {
            return true;
        }
        if budget == 0 {
            return false;
        }
        let snapshot = self.source.snapshot.clone();
        let Some(view) = snapshot.board_view(self.source.target) else {
            return false;
        };
        let rules = self.source.effective.values;
        match self.phase {
            0 => {
                let footprints: Vec<_> = view.footprints_range(self.work, budget.min(32)).collect();
                self.courtyards.extend(footprints.iter().filter_map(super::courtyard::Courtyard::capture));
                self.lands.extend(lands_from_footprints(footprints.into_iter()));
                self.work = self.work.saturating_add(budget.min(32));
                if self.work < self.source.snapshot.board.footprints.len() {
                    return false;
                }
                let arcs = view.arc_tracks().iter().map(ArcGeometry::from_track).collect::<Result<Vec<_>, _>>();
                match arcs {
                    Ok(arcs) => self.arcs = arcs,
                    Err(message) => {
                        self.report = Some(view.unsupported_geometry(&self.source.effective, message));
                        self.phase = 10;
                        return true;
                    }
                }
                let items = CopperItems { lands: &self.lands, tracks: view.tracks(), vias: view.vias(), arcs: view.arc_tracks() };
                self.builder = Some(if self.arcs.is_empty() {
                    IslandBuilder::new(items.lands, items.tracks, items.vias)
                } else {
                    IslandBuilder::with_arc_geometries(items, &self.arcs)
                });
            }
            1 => {
                if !self.builder.as_mut().is_some_and(|b| b.step(budget)) {
                    self.work = self.work.saturating_add(budget);
                    return false;
                }
                if let Some(builder) = self.builder.take() {
                    let items = CopperItems { lands: &self.lands, tracks: view.tracks(), vias: view.vias(), arcs: view.arc_tracks() };
                    (self.copper, self.members) = builder.finish_with_arcs(items);
                    self.builder = Some(if self.arcs.is_empty() {
                        IslandBuilder::pad_contacts(items.lands, items.tracks, items.vias, &self.members)
                    } else {
                        IslandBuilder::with_arc_geometries(items, &self.arcs).resume_pad_contacts(&self.members)
                    });
                }
            }
            2 => {
                if !self.builder.as_mut().is_some_and(|b| b.step_pads(self.lands.len(), budget)) {
                    self.work = self.work.saturating_add(budget);
                    return false;
                }
                if let Some(builder) = self.builder.take() {
                    let items = CopperItems { lands: &self.lands, tracks: view.tracks(), vias: view.vias(), arcs: view.arc_tracks() };
                    let (_, merged) = builder.finish_with_arcs(items);
                    self.geometry = Some(BoardGeometry::project_contacts(
                        view,
                        std::mem::take(&mut self.lands),
                        self.copper.clone(),
                        std::mem::take(&mut self.members),
                        merged,
                        std::mem::take(&mut self.arcs),
                    ));
                }
            }
            3 => {
                if let Some(g) = &self.geometry {
                    self.class_rules = capture_class_rules(view, g, &self.source.effective, &mut self.found);
                    self.clearance_walk = Some(g.clearance_walk(rules.clearance_nm, self.class_rules.as_ref()));
                }
            }
            4 => {
                if self.zone_problems.is_none() && !self.step_zones(view, budget, report) {
                    return false;
                }
                if self.canceled.load(Ordering::Acquire) {
                    self.phase = 10;
                    return true;
                }
                // Preserve original finding order; never add findings from a pending cursor.
                view.check_dimensions(rules, self.class_rules.as_ref(), &mut self.found);
                if let Some(g) = &self.geometry {
                    view.check_plated_rings(&g.lands, rules, self.class_rules.as_ref(), &mut self.found);
                    BoardView::add_zone_problems(self.zone_problems.take().unwrap_or_default(), &mut self.found);
                    let members = self.zone_fill.as_ref().map_or(&g.members, |fill| &fill.members);
                    view.check_shorts(&g.lands, members, &g.items, &mut self.found);
                }
            }
            5 => {
                if let (Some(g), Some(walk)) = (&self.geometry, &mut self.clearance_walk) {
                    let mut done = false;
                    for _ in 0..budget {
                        let (i, j) = match walk.step() {
                            PairStep::Pending => continue,
                            PairStep::Pair(i, j) => (i, j),
                            PairStep::Done => {
                                done = true;
                                break;
                            }
                        };
                        self.work += 1;
                        if let Some(d) = g.clearance_decision(i, j, rules.clearance_nm, self.class_rules.as_ref())
                            && d.clearance_violation
                        {
                            let (a, b) = (&g.items[i], &g.items[j]);
                            let message = super::clearance_message(a, b, d.gap_nm, d.clearance_nm);
                            let mut names = vec![a.name.clone(), b.name.clone()];
                            names.sort();
                            self.found.push(Violation {
                                kind: Kind::Clearance,
                                message,
                                at: super::clearance_marker(a, b),
                                items: names,
                                nets: Vec::new(),
                            });
                        }
                    }
                    if !done {
                        return false;
                    }
                }
                self.clearance_walk = None;
            }
            6 => {
                let copper = self.zone_fill.as_ref().map_or(&self.copper, |fill| &fill.copper);
                if let Ok(r) = view.ratsnest_with_copper(copper) {
                    for l in r.lines {
                        self.found.push(Violation {
                            kind: Kind::Unconnected,
                            message: "Unrouted connection".into(),
                            at: midpoint(l.from.position, l.to.position),
                            items: vec![
                                format!("{}:{}", l.from.footprint, l.from.pad.number.as_str()),
                                format!("{}:{}", l.to.footprint, l.to.pad.number.as_str()),
                            ],
                            nets: Vec::new(),
                        });
                    }
                }
            }
            7 => {
                if let Some(g) = &self.geometry {
                    let end = self.work.saturating_add(budget).min(g.items.len());
                    view.check_outline(&g.items[self.work..end], rules, self.class_rules.as_ref(), &mut self.found);
                    self.work = end;
                    if end < g.items.len() {
                        return false;
                    }
                    // Empty boards still check authored outlines.
                    if g.items.is_empty() {
                        view.check_outline(&[], rules, self.class_rules.as_ref(), &mut self.found);
                    }
                }
                self.cursor = (0, 1);
            }
            8 => {
                for _ in 0..budget {
                    let (i, j) = self.cursor;
                    if i >= self.courtyards.len() {
                        break;
                    }
                    if j >= self.courtyards.len() {
                        self.cursor = (i + 1, i + 2);
                        continue;
                    }
                    self.cursor.1 += 1;
                    self.work += 1;
                    if let Some(violation) = self.courtyards[i].overlap(&self.courtyards[j]) {
                        self.found.push(violation);
                    }
                }
                if self.cursor.0 < self.courtyards.len() {
                    return false;
                }
            }
            9 => {
                let mut report = std::mem::take(&mut self.found).finish(rules, self.source.effective.sources.clone());
                report.class_rules = self.class_rules.take();
                self.report = Some(report);
            }
            _ => {}
        }
        self.phase += 1;
        self.work = 0;
        self.phase == 10
    }
    fn step_zones(&mut self, view: BoardView<'_>, budget: usize, report: &mut dyn FnMut(CheckProgress)) -> bool {
        if view.zones().is_empty() {
            self.zone_fill = view.filled_zones().and_then(Result::ok);
            return true;
        }
        if self.zone_diagnostics.is_none() {
            let Some(mut worker) = self.zone_worker.take() else {
                self.zone_problems = Some(fill::unavailable(view, "Copper pours are removed. Use Pour copper to fill zones.".into()));
                return true;
            };
            if !worker.step_reporting(1, report) {
                self.zone_worker = Some(worker);
                return false;
            }
            let fill = match worker.take_result() {
                Ok(Some(fill)) => fill,
                Ok(None) => {
                    // Fill returned no output only after cancellation or lost source authority.
                    self.canceled.store(true, Ordering::Release);
                    return true;
                }
                Err(message) => {
                    self.zone_problems = Some(fill::unavailable(view, message));
                    return true;
                }
            };
            self.zone_fill = Some(fill.clone());
            if let Some(g) = &self.geometry {
                match Diagnostics::new(view, g, self.source.effective.values, fill) {
                    Ok(diagnostics) => self.zone_diagnostics = Some(diagnostics),
                    Err(message) => {
                        self.zone_problems = Some(fill::unavailable(view, message));
                        return true;
                    }
                }
            }
            return self.zone_diagnostics.is_none();
        }
        if self.zone_diagnostics.is_some() {
            for step_index in 0..budget {
                if self.canceled.load(Ordering::Acquire) {
                    return true;
                }
                let Some(diagnostics) = self.zone_diagnostics.as_mut() else {
                    break;
                };
                let step = diagnostics.step(view, Some(&self.canceled));
                if self.canceled.load(Ordering::Acquire) {
                    return true;
                }
                match step {
                    Ok(None) => {
                        if step_index + 1 < budget {
                            report(self.progress());
                            if self.canceled.load(Ordering::Acquire) {
                                return true;
                            }
                        }
                        continue;
                    }
                    Ok(Some(problems)) => self.zone_problems = Some(problems),
                    Err(message) => self.zone_problems = Some(fill::unavailable(view, message)),
                }
                self.zone_diagnostics = None;
                return true;
            }
        }
        false
    }

    /// Consume a complete report once; pending and canceled work never masquerades as a pass.
    pub fn take_report(&mut self) -> Option<Report> {
        self.report.take().filter(|_| !self.canceled.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        board::track::tests::{routed_fixture, view},
        persistence::encode_documents,
    };
    use std::sync::Arc;

    /// Every batch size agrees with the complete checker, including request-local provenance.
    /// Pending work and report consumption leave the source bytes and undo revision intact.
    #[test]
    fn resumable_check_agrees_with_complete_reference_and_preserves_source() {
        let mut session = routed_fixture();
        super::super::tests::outline(&mut session);
        let board = view(&session).target;
        let before = session.snapshot().unwrap();
        let bytes = encode_documents(before.clone()).unwrap();
        let revision = session.revision();
        for params in [json!({"board":board.board}), json!({"board":board.board,"clearance_nm":300_000})] {
            let expected = session.check_design(&params).unwrap();
            for budget in [1, 7, 256, 4096] {
                let mut job = session.design_check_job(&params).unwrap();
                assert!(!job.step(0));
                assert!(job.take_report().is_none());
                let mut steps = 0;
                while !job.step(budget) {
                    steps += 1;
                    assert!(steps < 100_000);
                    assert!(job.take_report().is_none());
                }
                assert_eq!(json!(job.take_report().unwrap()), expected, "budget={budget}");
                assert!(job.take_report().is_none());
                assert!(job.step(1));
                assert!(job.source().is_current(&session));
            }
        }
        assert!(Arc::ptr_eq(&before, &session.snapshot().unwrap()));
        assert_eq!(revision, session.revision());
        assert_eq!(bytes, encode_documents(session.snapshot().unwrap()).unwrap());
    }

    /// Reopening the identical document or editing/undoing cannot revive old report authority.
    #[test]
    fn source_authority_expires_across_session_reopen_edits_and_undo() {
        let mut s = routed_fixture();
        let p = s.snapshot().unwrap();
        let job = s.design_check_job(&json!({})).unwrap();
        let mut other = Session::default();
        other.open_snapshot(p.clone());
        assert!(!job.source().is_current(&other));
        s.apply(crate::SET_RULES, &json!({"board":p.board_target().unwrap().board,"rules":Rules{min_track_width_nm:200_000,..Rules::default()},"expected_revision":s.revision()})).unwrap();
        assert!(!job.source().is_current(&s));
        s.apply("edit.undo", &Value::Null).unwrap();
        assert!(!job.source().is_current(&s));
        let job = s.design_check_job(&json!({})).unwrap();
        s.open_snapshot(p);
        assert!(!job.source().is_current(&s));
    }

    /// Existing short fixtures cover direct pads, tracks and vias with zero/equal clearances.
    #[test]
    fn resumable_short_findings_agree_for_all_contact_paths() {
        use super::super::short_tests::{Bridge, bridged_split};
        for bridge in [Bridge::Pads, Bridge::Track, Bridge::Vias] {
            let s = bridged_split(bridge);
            for clearance in [0, 200_000] {
                let params = json!({"clearance_nm":clearance});
                let expected = s.check_design(&params).unwrap();
                let mut job = s.design_check_job(&params).unwrap();
                while !job.step(3) {}
                assert_eq!(json!(job.take_report().unwrap()), expected);
            }
        }
    }

    /// A high-finding workload retains exactly the canonical first page and complete counts.
    #[test]
    fn findings_retention_is_bounded_and_canonically_ordered() {
        let mut findings = Findings::default();
        for x in (0..10_000).rev() {
            findings.push(Violation {
                kind: Kind::Clearance,
                message: format!("{x}"),
                at: Point { x_nm: x, y_nm: 0 },
                items: Vec::new(),
                nets: Vec::new(),
            });
            assert!(findings.listed.len() <= MAX_LISTED);
        }
        let report = findings.finish(Rules::default(), BTreeMap::new());
        assert_eq!(report.total, 10_000);
        assert_eq!(report.counts[&Kind::Clearance], 10_000);
        assert_eq!(report.violations.len(), MAX_LISTED);
        assert_eq!(report.violations[0].at.x_nm, 0);
        assert_eq!(report.violations.last().unwrap().at.x_nm, 999);
    }
}
