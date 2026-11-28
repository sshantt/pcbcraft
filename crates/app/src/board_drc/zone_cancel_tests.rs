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
    let stock = Regions::polygon(&[[-3_000_000, -3_000_000], [13_000_000, -3_000_000], [13_000_000, 5_000_000], [-3_000_000, 5_000_000]]).unwrap();
    let pad = Regions::rounded_core(&[[0, 0], [150_000, 0], [150_000, 150_000], [0, 150_000]], 25_000.).unwrap();
    let cutters: Vec<_> = (0..1050).map(|i| pad.place_profile([-2_000_000 + (i % 50) * 290_000, -2_000_000 + (i / 50) * 290_000]).unwrap()).collect();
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
}

impl Work for GatedCheck {
    type Output = Report;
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
        if self.gate.is_some() {
            let done = self.job.step(1);
            let progress = self.job.progress();
            if progress.stage == "Checking zone width windows"
                && progress.completed == 2
                && let Some((entered, release)) = self.gate.take()
            {
                // The root split, and we visited its first child without finishing the stage.
                assert!(!done);
                assert!(self.job.take_report().is_none());
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(self.job.cancellation().load(Ordering::Acquire));
                // Still inside the native worker's batch: the engine must abort, rather
                // than drain the known remaining dense diagnostic work before returning.
                assert!(self.job.step(budget));
                assert!(self.job.take_report().is_none());
                return true;
            }
            done
        } else {
            self.job.step(budget)
        }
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
    let mut queue = Queue::default();
    queue.enable_native_worker();
    // Limit the test to a single available permit, so replacement success proves reuse.
    let _other_slot = native::WorkerSlot::acquire().unwrap();
    let job = session.design_check_job(&json!({"min_track_width_nm":150_000})).unwrap();
    let canceled = job.cancellation();
    queue.submit(Request { id: 1, job: GatedCheck { job, gate: Some((entered_tx, release_rx)) } });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    let params = json!({"min_track_width_nm":0});
    let replacement = session.design_check_job(&params).unwrap();
    queue.cancel();
    queue.submit(Request { id: 2, job: GatedCheck { job: replacement, gate: None } });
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
