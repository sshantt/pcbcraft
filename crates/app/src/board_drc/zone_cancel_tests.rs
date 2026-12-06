#![allow(clippy::unwrap_used)]

use super::{CheckJob, CheckProgress, CheckSource, Queue, Report, Request, Work, native};
use pcbcraft_engine::{
    Session,
    board::fill::worker,
    persistence::{decode_documents, encode_documents},
};
use pcbcraft_geometry::planar::Regions;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

/// Warm the immutable fill slot with the dense assembled-plane geometry used by the
/// engine regression: 1,050 separated eight-edge clearances, in one retained island.
fn dense_board() -> Session {
    let harness = crate::tests::board_fill::board();
    let mut session = Session::default();
    let documents = encode_documents(harness.state().session.snapshot().unwrap()).unwrap();
    session.open_snapshot(decode_documents(&documents).unwrap());
    let target = session.project().unwrap().board_target().unwrap();
    let mut fill = session.prepare_zone_fill(target, false).unwrap();
    let mut response: Value = serde_json::from_str(&worker::execute(&fill.worker_request().unwrap())).unwrap();
    let stock = Regions::polygon(&[[-3_000_000, -3_000_000], [13_000_000, -3_000_000], [13_000_000, 13_000_000], [-3_000_000, 13_000_000]]).unwrap();
    let pad = Regions::rounded_core(&[[0, 0], [150_000, 0], [150_000, 150_000], [0, 150_000]], 25_000.).unwrap();
    // Place one clearance in the first depth-1 quadrant so the first window finishes quickly
    // before the cancellation gate while the island still exceeds the whole-island budget.
    let mut cutters = Vec::with_capacity(1050);
    cutters.push(pad.place_profile([0, 0]).unwrap());
    cutters.extend((0..1049).map(|i| pad.place_profile([-2_000_000 + (i % 50) * 290_000, 6_000_000 + (i / 50) * 290_000]).unwrap()));
    let region = stock.subtract_independent_enclosed(&cutters).unwrap().unwrap();
    assert_eq!((region.region_count(), region.hole_count()), (1, 1050));
    let mesh = region.display_mesh(5_000).unwrap();
    let islands = response.pointer_mut("/result/Ok/zones/0/islands").unwrap();
    *islands = json!([{"region":region.worker_bytes().unwrap(),"mesh":mesh,"contacts":[]}]);
    let accepted = fill.accept_worker_response(&response.to_string()).unwrap().unwrap();
    assert_eq!(accepted.zones[0].islands[0].region.hole_count(), 1050);
    session
}

struct GatedCheck {
    job: CheckJob,
    gate: Option<(SyncSender<()>, Receiver<()>)>,
    windows_seen: Arc<std::sync::atomic::AtomicUsize>,
}

impl Work for GatedCheck {
    type Output = Report;
    type Source = CheckSource;
    fn source(&self) -> &CheckSource {
        self.job.source()
    }
    fn progress(&self) -> CheckProgress {
        self.job.progress()
    }
    fn cancellation(&self) -> Option<Arc<AtomicBool>> {
        Work::cancellation(&self.job)
    }
    fn step(&mut self, budget: usize) -> bool {
        Work::step(&mut self.job, budget)
    }
    fn step_reporting(&mut self, budget: usize, report: &mut dyn FnMut(CheckProgress)) -> bool {
        assert_eq!(budget, 256);
        let gate = &mut self.gate;
        let windows_seen = &self.windows_seen;
        Work::step_reporting(&mut self.job, budget, &mut |progress| {
            // Publish progress to native::Running before parking so queue.progress() sees it.
            report(progress);
            if progress.stage == "Checking zone width windows" {
                windows_seen.fetch_max(progress.completed, Ordering::AcqRel);
            }
            if progress.stage == "Checking zone width windows"
                && progress.completed == 2
                && let Some((entered, release)) = gate.take()
            {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(10)).unwrap();
            }
        })
    }
    fn take_output(&mut self) -> Result<Option<Report>, String> {
        Work::take_output(&mut self.job)
    }
}

/// Cancel in native width fallback, then admit an already-queued replacement with
/// only one worker permit available. No partial report or authored side effect escapes.
#[test]
fn native_zone_width_cancel_releases_queued_replacement() {
    let _lock = native::TEST_LOCK.lock().unwrap();
    let session = dense_board();
    let snapshot = session.snapshot().unwrap();
    let bytes = encode_documents(snapshot.clone()).unwrap();
    let revision = session.revision();
    let undo = session.next_undo_is_authored();
    let (entered_tx, entered) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let windows_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut queue = Queue::default();
    queue.enable_native_worker();
    // Limit the test to a single available permit, so replacement success proves reuse.
    let _other_slot = native::WorkerSlot::acquire().unwrap();
    let job = session.design_check_job(&json!({"min_track_width_nm":150_000})).unwrap();
    let canceled = job.cancellation();
    queue.submit(Request { id: 1, job: GatedCheck { job, gate: Some((entered_tx, release_rx)), windows_seen: windows_seen.clone() } });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(queue.progress(), Some(CheckProgress { stage: "Checking zone width windows", completed: 2, total: 0 }));
    let params = json!({"min_track_width_nm":0});
    let replacement = session.design_check_job(&params).unwrap();
    queue.cancel();
    queue.submit(Request { id: 2, job: GatedCheck { job: replacement, gate: None, windows_seen: Arc::default() } });
    assert!(queue.poll().is_none(), "the active worker is still at the gate");
    assert!(canceled.load(Ordering::Acquire));
    release.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut finish = || loop {
        if let Some(done) = queue.poll() {
            break done;
        }
        assert!(Instant::now() < deadline, "native completion watchdog expired");
        std::thread::sleep(Duration::from_millis(1));
    };
    let old = finish();
    assert_eq!(old.id, 1);
    assert!(!old.retryable());
    assert!(matches!(old.report, Ok(None)));
    assert_eq!(windows_seen.load(Ordering::Acquire), 2, "cancel must stop within the same 256-step batch");
    let new = finish();
    assert_eq!(new.id, 2);
    assert!(!new.retryable());
    assert!(new.source.is_current(&session));
    assert_eq!(json!(new.report.unwrap().unwrap()), session.check_design(&params).unwrap());
    assert!(!queue.busy());
    assert_eq!(native::ACTIVE_WORKERS.load(Ordering::Acquire), 1);
    assert_eq!(session.revision(), revision);
    assert_eq!(session.next_undo_is_authored(), undo);
    assert!(Arc::ptr_eq(&session.snapshot().unwrap(), &snapshot));
    assert_eq!(encode_documents(session.snapshot().unwrap()).unwrap(), bytes);
}
