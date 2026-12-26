//! Resumable routing reviews and the runtime receipts that let a later ask collect them.
//!
//! A [`RoutingJob`] performs the same review as [`Session::routing_job_report`] in bounded
//! phases over the captured snapshot, so a host can run it on the shared snapshot queue or hand
//! out a [`RoutingReceipt`] when the request's wait is shorter than the job. Receipts are
//! runtime state only: they are never saved, never enter undo history and carry no format
//! number. Requesting, asking and reading are read-only. A host can apply a finished report
//! directly or queue its recheck and then call [`Session::commit_routing_apply`].

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use serde::Serialize;
use uuid::Uuid;

use super::{CheckedSnapshot, CommandError, Project, ProposalDrcReport, RoutingJobOutcome, RoutingJobReport, RoutingProposal, RoutingRun, Session};
use crate::{
    ADD_TRACKS,
    board::{
        drc::{CheckJob, Page},
        work::{Progress, Source},
    },
};

/// Most unfinished routing jobs one [`RoutingJobs`] keeps behind receipts. A submit that would
/// need another receipt is refused with [`CommandError::CapExceeded`]; a live job is never
/// evicted to make room. Collect or cancel one first.
pub const MAX_LIVE_ROUTING_RECEIPTS: usize = 4;

/// Closed receipts remembered so that the owning session asking again answers "already collected"
/// or "stale" instead of "unknown". The oldest closed receipt is forgotten first and then reads
/// as unknown.
pub const MAX_CLOSED_ROUTING_RECEIPTS: usize = 64;

/// Phases of a finished run: build the candidate, check the baseline, check the candidate,
/// assemble the report. Incomplete, canceled and failed runs only assemble.
const CHECKED_PHASES: usize = 4;

/// Build an incremental [`CheckJob`] over a detached routing snapshot sharing `canceled`.
fn detached_check(source: &Source, snapshot: Arc<Project>, canceled: &Arc<AtomicBool>) -> CheckJob {
    let check_source = Source { fill_authority: snapshot.fill_authority(), fill_slot_stamp: None, snapshot, ..source.clone() };
    CheckJob::for_detached_snapshot(check_source, Page::default(), Arc::clone(canceled))
}

/// Where a resumable review or apply preparation stands. Each variant owns only the snapshot
/// work still needed, driving incremental [`CheckJob`] instances for both snapshots.
enum Phase {
    Build,
    Baseline { check: Box<CheckJob>, candidate: Arc<Project>, zone_requested: bool },
    Candidate { baseline: Box<CheckedSnapshot>, candidate: Arc<Project>, check: Box<CheckJob>, zone_requested: bool },
    Assemble { drc: Option<Box<ProposalDrcReport>>, candidate: Option<Arc<Project>> },
    Done,
}

impl Phase {
    /// Advance at most one incremental work batch (`budget` checker units, or one build step).
    /// Yields right after entering `Baseline` and `Candidate` so browser hosts can dispatch
    /// isolated zone-fill work before any checker phase runs.
    fn step_incremental(
        &mut self,
        budget: usize,
        proposal: &RoutingProposal,
        source: &Source,
        canceled: &Arc<AtomicBool>,
    ) -> Result<(), CommandError> {
        match self {
            Self::Build => {
                let baseline = Arc::new(proposal.baseline()?);
                let candidate = Arc::new(proposal.build_candidate(&baseline)?);
                let check = Box::new(detached_check(source, baseline, canceled));
                *self = Self::Baseline { check, candidate, zone_requested: false };
            }
            Self::Baseline { check, .. } => {
                if !check.step(budget) {
                    return Ok(());
                }
                let Self::Baseline { mut check, candidate, .. } = std::mem::replace(self, Self::Done) else {
                    return Ok(());
                };
                let baseline = check.take_report_with_connectivity().ok_or_else(|| CommandError::NotFound("board unavailable".into()))?;
                let next_check = Box::new(detached_check(source, Arc::clone(&candidate), canceled));
                *self = Self::Candidate { baseline: Box::new(baseline), candidate, check: next_check, zone_requested: false };
            }
            Self::Candidate { check, .. } => {
                if !check.step(budget) {
                    return Ok(());
                }
                let Self::Candidate { baseline, candidate, mut check, .. } = std::mem::replace(self, Self::Done) else {
                    return Ok(());
                };
                let checked = check.take_report_with_connectivity().ok_or_else(|| CommandError::NotFound("board unavailable".into()))?;
                *self = Self::Assemble { drc: Some(Box::new(ProposalDrcReport::compare(*baseline, checked))), candidate: Some(candidate) };
            }
            Self::Assemble { .. } | Self::Done => {}
        }
        Ok(())
    }

    /// Supply the next isolated browser zone-fill request for the active snapshot check, at most
    /// once per snapshot so browser hosts never fall back to foreground zone geometry.
    fn next_browser_zone_request(&mut self) -> Option<Result<String, String>> {
        match self {
            Self::Baseline { check, zone_requested, .. } | Self::Candidate { check, zone_requested, .. } => {
                if *zone_requested {
                    return None;
                }
                *zone_requested = true;
                check.browser_zone_request()
            }
            Self::Build | Self::Assemble { .. } | Self::Done => None,
        }
    }

    /// Deliver an isolated browser worker zone-fill response to the active snapshot check.
    fn accept_browser_zones(&mut self, response: &str) -> Result<(), String> {
        match self {
            Self::Baseline { check, .. } | Self::Candidate { check, .. } => check.accept_browser_zones(response),
            Self::Build | Self::Assemble { .. } | Self::Done => Err("No isolated routing zone work was requested.".into()),
        }
    }
}

/// Capture the snapshot [`Source`] shared by [`RoutingJob`] and [`RoutingApplyJob`].
fn capture_routing_source(session: &Session, proposal: &RoutingProposal) -> Result<Source, CommandError> {
    let snapshot = proposal.authority.snapshot().clone();
    let source = Source {
        fill_authority: snapshot.fill_authority(),
        fill_slot_stamp: None,
        session: session.clearance_identity.clone(),
        opening: session.history_root_revision(),
        revision: proposal.authority.revision(),
        target: proposal.authority.target(),
        effective: proposal.authority.rules().clone(),
        snapshot,
    };
    // Another session sharing the source can change pour policy during capture.
    if !source.is_current(session) || !proposal.is_current(session) {
        return Err(CommandError::StaleRevision { current: session.revision() });
    }
    Ok(source)
}

/// A resumable review of one routing proposal over its captured snapshot.
///
/// [`Self::step`] advances by phase count (4 phases for checked runs) for receipt hosts;
/// [`Self::step_incremental`] advances in small [`CheckJob`] batches with cooperative
/// cancellation and isolated browser zone-fill handoff for interactive UI queues. Dropping
/// the job discards its work without publishing anything.
pub struct RoutingJob {
    source: Source,
    checks: bool,
    canceled: Arc<AtomicBool>,
    phase: Phase,
    inputs: Option<(RoutingProposal, RoutingRun)>,
    result: Option<Result<RoutingJobReport, CommandError>>,
}

impl std::fmt::Debug for RoutingJob {
    /// Debug output exposes progress without formatting captured project contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingJob").field("progress", &self.progress()).field("result", &self.result.is_some()).finish()
    }
}

/// Background-checked routing proposal ready for fast UI-thread publication through
/// [`Session::commit_routing_apply`]. Only [`RoutingApplyJob`] constructs one.
pub struct PreparedRoutingApply {
    proposal: RoutingProposal,
    candidate: Project,
}

impl std::fmt::Debug for PreparedRoutingApply {
    /// Debug output omits captured project contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRoutingApply").field("tracks", &self.proposal.tracks.len()).field("vias", &self.proposal.vias.len()).finish()
    }
}

impl PreparedRoutingApply {
    /// Consume the validated proposal and detached candidate for [`Session::commit_routing_apply`].
    pub(super) fn into_parts(self) -> (RoutingProposal, Project) {
        (self.proposal, self.candidate)
    }
}

/// Resumable candidate build and two-snapshot DRC before [`Session::commit_routing_apply`].
/// Native hosts queue this on a worker; browser hosts dispatch zone fills to isolated workers
/// between incremental checker batches.
pub struct RoutingApplyJob {
    source: Source,
    checks: bool,
    canceled: Arc<AtomicBool>,
    phase: Phase,
    proposal: Option<RoutingProposal>,
    result: Option<Result<PreparedRoutingApply, CommandError>>,
}

impl std::fmt::Debug for RoutingApplyJob {
    /// Debug output exposes progress without formatting captured project contents.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingApplyJob").field("progress", &self.progress()).field("result", &self.result.is_some()).finish()
    }
}

impl Session {
    /// Capture a resumable review of `proposal` without building the candidate or running a
    /// design check, and without edits or an undo entry.
    ///
    /// Refuses stale authority and rules that differ from the live board, as the synchronous
    /// review does; a finished run also refuses copper touching an unassigned pad. The DRC
    /// comparison runs later in [`RoutingJob::step`] or [`RoutingJob::step_incremental`].
    pub fn routing_job(&self, proposal: RoutingProposal, run: RoutingRun) -> Result<RoutingJob, CommandError> {
        let query = self.routing_proposal_source(&proposal)?;
        let checks = matches!(run.outcome, RoutingJobOutcome::Finished);
        if checks && !proposal.is_empty() {
            proposal.refuse_unassigned_contacts(&query)?;
        }
        let source = capture_routing_source(self, &proposal)?;
        let phase = if checks { Phase::Build } else { Phase::Assemble { drc: None, candidate: None } };
        Ok(RoutingJob { source, checks, canceled: Arc::new(AtomicBool::new(false)), phase, inputs: Some((proposal, run)), result: None })
    }

    /// Capture a resumable apply-preparation job for `proposal` without running DRC or zone
    /// fills on the UI thread, and without mutating the board or undo history.
    pub fn prepare_routing_apply(&self, proposal: RoutingProposal) -> Result<RoutingApplyJob, CommandError> {
        self.authorize_command(ADD_TRACKS)?;
        proposal.check_capacity(0)?;
        let query = self.routing_proposal_source(&proposal)?;
        let checks = !proposal.is_empty();
        if checks {
            query.complete_view()?.profile_drawings().map_err(CommandError::InvalidParams)?;
            proposal.refuse_unassigned_contacts(&query)?;
        }
        let source = capture_routing_source(self, &proposal)?;
        let phase = if checks { Phase::Build } else { Phase::Assemble { drc: None, candidate: None } };
        Ok(RoutingApplyJob { source, checks, canceled: Arc::new(AtomicBool::new(false)), phase, proposal: Some(proposal), result: None })
    }
}

impl RoutingJob {
    /// Captured authority. Hosts check it is still current before handing out the report.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// Shared cooperative cancellation flag also sampled by detached zone fills.
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.canceled)
    }

    /// Completed phases out of the phases this run needs. Work units, not a time estimate.
    pub fn progress(&self) -> Progress {
        let total = if self.checks { CHECKED_PHASES } else { 1 };
        let (stage, completed) = match &self.phase {
            Phase::Build => ("Building routing candidate", 0),
            Phase::Baseline { .. } => ("Checking routing baseline", 1),
            Phase::Candidate { .. } => ("Checking routing candidate", 2),
            Phase::Assemble { .. } => ("Assembling routing report", total - 1),
            Phase::Done => ("Routing review finished", total),
        };
        Progress { stage, completed, total }
    }

    /// Advance at most `budget` phases and return whether the job has finished. A zero budget
    /// makes no progress. A refusal ends the job; [`Self::take_result`] returns it.
    pub fn step(&mut self, budget: usize) -> bool {
        for _ in 0..budget {
            // Receipt hosts budget whole phases. Drain just this phase using the same checker
            // as the interactive queues, including its cancellation checks between batches.
            let phase = std::mem::discriminant(&self.phase);
            while std::mem::discriminant(&self.phase) == phase {
                if self.step_incremental(4096) {
                    return true;
                }
            }
        }
        matches!(self.phase, Phase::Done)
    }

    /// Advance at most one incremental work batch (`budget` checker units) and return whether
    /// the job has finished. A zero budget makes no progress; cooperative cancellation ends
    /// the job with no result.
    pub fn step_incremental(&mut self, budget: usize) -> bool {
        if matches!(self.phase, Phase::Done) {
            return true;
        }
        if budget == 0 {
            return false;
        }
        if self.canceled.load(Ordering::Acquire) {
            self.phase = Phase::Done;
            return true;
        }
        if let Phase::Assemble { drc, .. } = &mut self.phase {
            self.result = Some(match self.inputs.take() {
                Some((proposal, run)) => Ok(RoutingJobReport::assemble(proposal, run, drc.take().map(|drc| *drc))),
                None => Err(CommandError::Unavailable("Routing job inputs were already consumed.".into())),
            });
            self.phase = Phase::Done;
            return true;
        }
        let step_result = match &self.inputs {
            Some((proposal, _)) => self.phase.step_incremental(budget, proposal, &self.source, &self.canceled),
            None => Err(CommandError::Unavailable("Routing job inputs were already consumed.".into())),
        };
        if let Err(error) = step_result {
            self.phase = Phase::Done;
            self.result = Some(Err(error));
            return true;
        }
        matches!(self.phase, Phase::Done)
    }

    /// Request isolated browser worker zone calculation for the current snapshot check, if any.
    pub fn next_browser_zone_request(&mut self) -> Option<Result<String, String>> {
        self.phase.next_browser_zone_request()
    }

    /// Retain validated isolated browser worker zone results for the current snapshot check.
    pub fn accept_browser_zones(&mut self, response: &str) -> Result<(), String> {
        self.phase.accept_browser_zones(response)
    }

    /// Consume only a terminal result, once. No partial review is ever exposed.
    pub fn take_result(&mut self) -> Result<Option<RoutingJobReport>, CommandError> {
        self.result.take().transpose()
    }
}

impl RoutingApplyJob {
    /// Captured authority. Hosts recheck it before committing the prepared apply.
    pub fn source(&self) -> &Source {
        &self.source
    }

    /// Shared cooperative cancellation flag also sampled by detached zone fills.
    pub fn cancellation(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.canceled)
    }

    /// Stage-level progress for the background apply preparation.
    pub fn progress(&self) -> Progress {
        let total = if self.checks { CHECKED_PHASES } else { 1 };
        let (stage, completed) = match &self.phase {
            Phase::Build => ("Preparing routing apply", 0),
            Phase::Baseline { .. } => ("Checking apply baseline", 1),
            Phase::Candidate { .. } => ("Checking apply candidate", 2),
            Phase::Assemble { .. } => ("Verifying routing apply", total - 1),
            Phase::Done => ("Routing apply ready", total),
        };
        Progress { stage, completed, total }
    }

    /// Advance at most one incremental work batch (`budget` checker units) and return whether
    /// preparation has finished. A zero budget makes no progress; cancellation leaves no result.
    pub fn step(&mut self, budget: usize) -> bool {
        if matches!(self.phase, Phase::Done) {
            return true;
        }
        if budget == 0 {
            return false;
        }
        if self.canceled.load(Ordering::Acquire) {
            self.phase = Phase::Done;
            return true;
        }
        if matches!(self.phase, Phase::Assemble { .. }) {
            let Phase::Assemble { drc, candidate } = std::mem::replace(&mut self.phase, Phase::Done) else {
                return true;
            };
            self.result = Some(self.finish_assemble(drc, candidate));
            return true;
        }
        let step_result = match &self.proposal {
            Some(proposal) => self.phase.step_incremental(budget, proposal, &self.source, &self.canceled),
            None => Err(CommandError::Unavailable("Routing apply inputs were already consumed.".into())),
        };
        if let Err(error) = step_result {
            self.phase = Phase::Done;
            self.result = Some(Err(error));
            return true;
        }
        matches!(self.phase, Phase::Done)
    }

    /// Validate the completed DRC comparison and package the detached candidate for commit.
    fn finish_assemble(
        &mut self,
        drc: Option<Box<ProposalDrcReport>>,
        candidate: Option<Arc<Project>>,
    ) -> Result<PreparedRoutingApply, CommandError> {
        let proposal = self.proposal.take().ok_or_else(|| CommandError::Unavailable("Routing apply inputs were already consumed.".into()))?;
        if !self.checks {
            let candidate = proposal.baseline()?;
            return Ok(PreparedRoutingApply { proposal, candidate });
        }
        let drc = drc.ok_or_else(|| CommandError::Unavailable("Routing apply DRC did not complete.".into()))?;
        if !drc.introduces_no_new_findings() {
            return Err(CommandError::InvalidParams("Routing proposal introduces design violations or exceeds the DRC page limit.".into()));
        }
        if !drc.checks_complete() {
            return Err(CommandError::Unavailable("Routing proposal requires a complete design check.".into()));
        }
        let candidate = candidate.ok_or_else(|| CommandError::Unavailable("Routing apply candidate missing.".into()))?;
        let candidate = Arc::try_unwrap(candidate).unwrap_or_else(|arc| (*arc).clone());
        Ok(PreparedRoutingApply { proposal, candidate })
    }

    /// Request isolated browser worker zone calculation for the current snapshot check, if any.
    pub fn next_browser_zone_request(&mut self) -> Option<Result<String, String>> {
        self.phase.next_browser_zone_request()
    }

    /// Retain validated isolated browser worker zone results for the current snapshot check.
    pub fn accept_browser_zones(&mut self, response: &str) -> Result<(), String> {
        self.phase.accept_browser_zones(response)
    }

    /// Consume only a terminal prepared apply or refusal, once.
    pub fn take_result(&mut self) -> Result<Option<PreparedRoutingApply>, CommandError> {
        self.result.take().transpose()
    }
}

/// Opaque handle for one routing job a host keeps running between asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RoutingReceipt(Uuid);

impl RoutingReceipt {
    /// Draw from the system generator, never an import's seeded identity stream: receipts are
    /// not identities, and must not be predictable by another client of the same host.
    fn fresh() -> Result<Self, CommandError> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| CommandError::Unavailable(format!("could not create a routing receipt: {error}")))?;
        Ok(Self(uuid::Builder::from_random_bytes(bytes).into_uuid()))
    }
}

impl std::fmt::Display for RoutingReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::str::FromStr for RoutingReceipt {
    type Err = CommandError;
    fn from_str(text: &str) -> Result<Self, CommandError> {
        Uuid::parse_str(text).map(Self).map_err(|_| CommandError::InvalidParams("A routing receipt must be a UUID.".into()))
    }
}

/// Answer to a submit or an ask.
#[derive(Debug)]
pub enum RoutingAsk {
    /// The job needs more work than this request's wait; ask again with the receipt.
    Pending { receipt: RoutingReceipt, progress: Progress },
    /// The finished review. It is handed out once, because it owns the only apply handle.
    Done(Box<RoutingJobReport>),
}

impl RoutingAsk {
    /// `pending` or `done`, as a client sees the job.
    pub fn state(&self) -> &'static str {
        match self {
            Self::Pending { .. } => "pending",
            Self::Done(_) => "done",
        }
    }
}

/// Why a receipt no longer has a live job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closed {
    Collected,
    Stale,
}

/// Retained status for one closed receipt, scoped to the session that captured it.
struct ClosedReceipt {
    receipt: RoutingReceipt,
    session: Arc<()>,
    why: Closed,
}

impl ClosedReceipt {
    /// Whether `session` owns this closed receipt.
    fn belongs_to(&self, session: &Session) -> bool {
        Arc::ptr_eq(&self.session, &session.clearance_identity)
    }
}

/// Host-owned routing jobs behind receipts: runtime state outside [`Session`], so it is never
/// cloned into snapshots, saved or recorded in undo history.
///
/// Every submit and ask advances a job by at most its budget in phases (see [`RoutingJob`]).
/// Only the capturing session can advance a job or retire it as stale after a board, revision,
/// opening or pour policy change. Hosts can cancel abandoned jobs by receipt when a session closes.
///
/// A report can be collected at most once. Repeat asks from the owning session return “already
/// collected” or [`CommandError::StaleRevision`] for the last 64 collected or stale receipts
/// ([`MAX_CLOSED_ROUTING_RECEIPTS`]); another session receives [`CommandError::NotFound`]. The
/// oldest record is evicted first; subsequent asks for that receipt return
/// [`CommandError::NotFound`].
#[derive(Default)]
pub struct RoutingJobs {
    live: BTreeMap<RoutingReceipt, RoutingJob>,
    closed: VecDeque<ClosedReceipt>,
}

impl std::fmt::Debug for RoutingJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingJobs").field("live", &self.live.len()).field("closed", &self.closed.len()).finish()
    }
}

impl RoutingJobs {
    /// Run `job` for up to `budget` phases. A job that finishes returns `done` with no receipt;
    /// otherwise it is kept behind a new receipt and `pending` is returned.
    ///
    /// This session's stale jobs are retired first. If [`MAX_LIVE_ROUTING_RECEIPTS`] jobs are still live across sessions, the
    /// submit is refused before any work and nothing is evicted.
    pub fn submit(&mut self, session: &Session, mut job: RoutingJob, budget: usize) -> Result<RoutingAsk, CommandError> {
        if !job.source.is_current(session) {
            return Err(CommandError::StaleRevision { current: session.revision() });
        }
        self.retire_stale(session);
        if self.live.len() >= MAX_LIVE_ROUTING_RECEIPTS {
            return Err(CommandError::CapExceeded(format!(
                "routing receipt capacity of {MAX_LIVE_ROUTING_RECEIPTS} live jobs is reached; collect or cancel one first"
            )));
        }
        let done = job.step(budget);
        if !job.source.is_current(session) {
            return Err(CommandError::StaleRevision { current: session.revision() });
        }
        if done {
            return finished(&mut job);
        }
        let receipt = self.fresh_receipt()?;
        let progress = job.progress();
        self.live.insert(receipt, job);
        Ok(RoutingAsk::Pending { receipt, progress })
    }

    /// Advance the receipt's job by up to `budget` phases. Returns `pending` with progress, or
    /// `done` once. A refusal from the review is also returned once and closes the receipt.
    ///
    /// If `session` does not own the receipt (whether live or in the retained closed history),
    /// returns [`CommandError::NotFound`] without advancing, removing or disclosing the job.
    pub fn ask(&mut self, session: &Session, receipt: RoutingReceipt, budget: usize) -> Result<RoutingAsk, CommandError> {
        let Some(job) = self.live.get_mut(&receipt) else {
            let closed = self.closed.iter().find_map(|entry| (entry.receipt == receipt && entry.belongs_to(session)).then_some(entry.why));
            return Err(match closed {
                Some(Closed::Collected) => CommandError::Unavailable(format!("routing receipt {receipt} was already collected")),
                Some(Closed::Stale) => CommandError::StaleRevision { current: session.revision() },
                None => CommandError::NotFound(format!("unknown routing receipt {receipt}")),
            });
        };
        if !job.source.belongs_to(session) {
            return Err(CommandError::NotFound(format!("unknown routing receipt {receipt}")));
        }
        // Pour authority may also change while a phase is running.
        let done = job.source.is_current(session) && job.step(budget);
        if !job.source.is_current(session) {
            if let Some(removed) = self.live.remove(&receipt) {
                self.close(receipt, removed.source.session, Closed::Stale);
            }
            return Err(CommandError::StaleRevision { current: session.revision() });
        }
        if !done {
            return Ok(RoutingAsk::Pending { receipt, progress: job.progress() });
        }
        let answer = finished(job);
        if let Some(removed) = self.live.remove(&receipt) {
            self.close(receipt, removed.source.session, Closed::Collected);
        }
        answer
    }

    /// Progress of a live job without advancing it.
    pub fn progress(&self, receipt: RoutingReceipt) -> Option<Progress> {
        self.live.get(&receipt).map(RoutingJob::progress)
    }

    /// Drop a live job unpublished. Returns false for an unknown or closed receipt.
    pub fn cancel(&mut self, receipt: RoutingReceipt) -> bool {
        self.live.remove(&receipt).is_some()
    }

    /// Number of unfinished jobs held behind receipts.
    pub fn live_receipts(&self) -> usize {
        self.live.len()
    }

    /// Remove this session's stale live jobs and record each receipt as stale for that session.
    fn retire_stale(&mut self, session: &Session) {
        let stale: Vec<_> = self
            .live
            .iter()
            .filter(|(_, job)| job.source.belongs_to(session) && !job.source.is_current(session))
            .map(|(&receipt, _)| receipt)
            .collect();
        for receipt in stale {
            if let Some(job) = self.live.remove(&receipt) {
                self.close(receipt, job.source.session, Closed::Stale);
            }
        }
    }

    /// Record a closed receipt with its owning session, evicting the oldest entry at capacity.
    fn close(&mut self, receipt: RoutingReceipt, session: Arc<()>, why: Closed) {
        if self.closed.len() >= MAX_CLOSED_ROUTING_RECEIPTS {
            self.closed.pop_front();
        }
        self.closed.push_back(ClosedReceipt { receipt, session, why });
    }

    /// Draw a random receipt distinct from every live and retained closed entry across sessions.
    fn fresh_receipt(&self) -> Result<RoutingReceipt, CommandError> {
        for _ in 0..4 {
            let receipt = RoutingReceipt::fresh()?;
            if !self.live.contains_key(&receipt) && !self.closed.iter().any(|entry| entry.receipt == receipt) {
                return Ok(receipt);
            }
        }
        Err(CommandError::Unavailable("could not create a unique routing receipt".into()))
    }
}

/// Hand out a finished job's report or refusal.
fn finished(job: &mut RoutingJob) -> Result<RoutingAsk, CommandError> {
    match job.take_result()? {
        Some(report) => Ok(RoutingAsk::Done(Box::new(report))),
        None => Err(CommandError::Unavailable("Routing job finished without a report.".into())),
    }
}
