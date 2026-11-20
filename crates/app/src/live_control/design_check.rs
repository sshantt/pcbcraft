//! Ticketed design checks share the live endpoint's existing bounded native checker queue.

use super::{LiveEditor, PcbApp, Request, snapshot_worker_failure};
use crate::ui_automation::Owner;
use pcbcraft_engine::board::drc::{CheckProgress, CheckSource};
use pcbcraft_mcp::{Failure, design_check as jobs, live::Editor as _};
use serde_json::Value;
use std::{sync::atomic::Ordering, time::Duration};

pub(super) struct TicketedCheck {
    ticket: jobs::Ticket,
    owner: Owner,
    source: CheckSource,
    progress: CheckProgress,
    result: Option<Result<Value, Failure>>,
}

impl std::fmt::Debug for TicketedCheck {
    /// Show completion without exposing the ticket, snapshot or report.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TicketedCheck").field("completed", &self.result.is_some()).finish_non_exhaustive()
    }
}

impl PcbApp {
    /// Handle the opt-in tool at the same authenticated boundary as blocking `pcb.check_design`.
    /// Return other requests to their existing dispatcher.
    pub(crate) fn handle_check_job(&mut self, ctx: &egui::Context, request: Request, chat: bool) -> Option<Request> {
        if request.body()["method"] != jobs::METHOD {
            return Some(request);
        }
        let result = if request.expired() {
            Err(jobs::cancelled())
        } else {
            jobs::Request::parse(&request.body()["params"]).and_then(|action| self.call_check_job(ctx, &request, chat, action))
        };
        request.answer(result);
        None
    }

    /// Attach the current authenticated endpoint (and, for Assistant, the open turn) to job access.
    fn check_owner(&self, chat: bool, generation: u64) -> Option<Owner> {
        if chat {
            (self.assistant.turn_open() && self.assistant.generation() == Some(generation))
                .then(|| self.assistant.automation_owner(generation))
                .flatten()
        } else {
            self.live_control.as_ref().filter(|live| live.current() == generation).map(|live| live.automation_owner(false, generation))
        }
    }

    /// Start captures a read-only engine job. Poll or cancel can only affect that same ticket
    /// and endpoint generation; they don't require command approval a second time.
    fn call_check_job(&mut self, ctx: &egui::Context, request: &Request, chat: bool, action: jobs::Request<'_>) -> Result<Value, Failure> {
        let owner = self.check_owner(chat, request.generation()).ok_or_else(jobs::cancelled)?;
        self.retire_check_ticket();
        let (id, cancel) = match action {
            jobs::Request::Start(params) => {
                let command = pcbcraft_engine::CHECK_DESIGN;
                if self.remote_check.queue.busy() || self.remote_check.ticketed.is_some() {
                    return Err(jobs::busy());
                }
                if let Some(reason) = (LiveEditor { app: self, ctx }).refusal(command) {
                    return Err(Failure::new(pcbcraft_engine::error_codes::ErrorCode::Unavailable, reason));
                }
                let job = self.session.design_check_job(params)?;
                let ticket = jobs::Ticket::new()?;
                let progress = job.progress();
                let response = ticket.progress(progress);
                self.remote_check.ticketed = Some(TicketedCheck { ticket, owner, source: job.source().clone(), progress, result: None });
                self.remote_check.queue.submit(crate::board_drc::jobs::Request { id: 0, job });
                ctx.request_repaint();
                return Ok(response);
            }
            jobs::Request::Poll(id) => (id, false),
            jobs::Request::Cancel(id) => (id, true),
        };
        let check = self
            .remote_check
            .ticketed
            .as_mut()
            .filter(|check| {
                std::sync::Arc::ptr_eq(&check.owner.stopped, &owner.stopped) && check.owner.generation == owner.generation && check.ticket.matches(id)
            })
            .ok_or_else(jobs::not_found)?;
        if cancel || !check.source.is_current(&self.session) {
            self.remote_check.ticketed = None;
            self.remote_check.queue.cancel();
            ctx.request_repaint();
            return Err(if cancel { jobs::cancelled() } else { jobs::stale(&self.session) });
        }
        if let Some(result) = check.result.take() {
            self.remote_check.ticketed = None;
            return result;
        }
        check.ticket.renew();
        Ok(check.ticket.progress(check.progress))
    }

    /// Revocation wins over publication and immediately releases the ticket. A canceled worker
    /// retains its capacity only until it acknowledges cancellation at its next batch boundary.
    fn retire_check_ticket(&mut self) {
        if self.remote_check.ticketed.as_ref().is_some_and(|check| {
            check.ticket.remaining().is_zero()
                || check.owner.stopped.load(Ordering::Acquire)
                || self
                    .check_owner(check.owner.chat, check.owner.generation)
                    .is_none_or(|owner| !std::sync::Arc::ptr_eq(&check.owner.stopped, &owner.stopped))
        }) {
            self.remote_check.ticketed = None;
            self.remote_check.queue.cancel();
        }
    }

    /// Service ticketed work without waiting or blocking the editor. Return false when the
    /// conventional request path should run (it also drains a retired ticket's worker).
    pub(super) fn poll_check_ticket(&mut self, ctx: &egui::Context) -> bool {
        self.retire_check_ticket();
        let Some(check) = &mut self.remote_check.ticketed else { return false };
        let queue = &mut self.remote_check.queue;
        if !check.source.is_current(&self.session) && check.result.is_none() {
            queue.cancel();
            check.result = Some(Err(jobs::stale(&self.session)));
        }
        if let Some(update) = queue.progress() {
            check.progress = update;
        }
        if let Some(done) = queue.poll()
            && check.result.is_none()
        {
            check.result = Some(
                done.report
                    .map_err(|message| snapshot_worker_failure(done.schedule_failure, message))
                    .and_then(|report| report.map(|report| jobs::completed(&done.source, report)).ok_or_else(jobs::cancelled)),
            );
        }
        ctx.request_repaint_after(if queue.busy() { Duration::from_millis(8) } else { check.ticket.remaining() });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_control::{LiveControl, RequestAuthority};
    use pcbcraft_engine::persistence::{encode_documents, encode_packed};
    use pcbcraft_mcp::{Backend, Headless};
    use serde_json::json;
    use std::{
        collections::hash_map::RandomState,
        fs,
        hash::BuildHasher,
        sync::{Arc, mpsc},
        time::Instant,
    };

    /// Cancel the same command after real progress in both backends, using the app's
    /// deterministic single-batch worker host and an on-disk command-generated project.
    #[test]
    fn design_check_midrun_cancel_preserves_saved_file_and_history() {
        let ctx = egui::Context::default();
        let mut app = PcbApp::default();
        app.session.apply("project.new", &json!({"create_board":true})).unwrap();
        let revision = app.session.revision();
        app.session.apply(pcbcraft_engine::PLACE_RESISTOR, &json!({"x_nm":0,"y_nm":0,"expected_revision":revision})).unwrap();
        let revision = app.session.revision();
        let documents = encode_documents(app.session.snapshot().unwrap()).unwrap();
        let live_before = app.session.inspect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.pc");
        fs::write(&path, encode_packed(app.session.snapshot().unwrap()).unwrap()).unwrap();
        let before = fs::read(&path).unwrap();
        let hasher = RandomState::new();
        let hash = hasher.hash_one(&before);
        let mut headless = Headless::with_project(pcbcraft_storage::open(&path).unwrap());
        let headless_before = headless.call("project.inspect", json!({})).unwrap();
        app.live_control = Some(LiveControl::start(&ctx).unwrap());
        let request = |app: &PcbApp, method: &str, args: Value| {
            let (reply, receive) = mpsc::sync_channel(1);
            let request = Request {
                body: json!({"method":method,"params":args}),
                deadline: Instant::now() + Duration::from_secs(2),
                reply,
                generation: app.live_control.as_ref().unwrap().current(),
                authority: Arc::new(RequestAuthority::default()),
            };
            (request, receive)
        };
        let live = |app: &mut PcbApp, args: Value| {
            let (request, receive) = request(app, jobs::METHOD, args);
            assert!(app.handle_check_job(&ctx, request, false).is_none());
            receive.try_recv().unwrap()
        };
        let blocking_request = |app: &PcbApp| request(app, "engine.execute", json!({"command":pcbcraft_engine::CHECK_DESIGN}));
        let start = json!({"action":"start"});
        let live_start = live(&mut app, start.clone())["result"].clone();
        let headless_start = headless.call(jobs::METHOD, start.clone()).unwrap();
        let live_ticket = &live_start["job"];
        let headless_ticket = &headless_start["job"];
        assert_eq!(live(&mut app, start)["code"], "busy");
        assert_eq!(live(&mut app, json!({"action":"cancel","job":headless_ticket}))["code"], "not_found");
        app.poll_remote_check(&ctx);
        app.poll_remote_check(&ctx);
        let live_progress = live(&mut app, json!({"action":"poll","job":live_ticket}));
        let headless_progress = headless.call(jobs::METHOD, json!({"action":"poll","job":headless_ticket})).unwrap();
        assert_eq!(live_progress["result"]["state"], "running");
        assert_eq!(headless_progress["state"], "running");
        assert_ne!(live_progress["result"]["progress"]["stage"], live_start["progress"]["stage"]);
        assert_ne!(headless_progress["progress"]["stage"], headless_start["progress"]["stage"]);
        assert_eq!(live(&mut app, json!({"action":"cancel","job":live_ticket}))["code"], "cancelled");
        assert_eq!(headless.call(jobs::METHOD, json!({"action":"cancel","job":headless_ticket})).unwrap_err().code(), "cancelled");
        app.poll_remote_check(&ctx);
        assert!(!app.remote_check.queue.busy());
        assert_eq!(live(&mut app, json!({"action":"poll","job":live_ticket}))["code"], "not_found");
        assert_eq!(headless.call(jobs::METHOD, json!({"action":"poll","job":headless_ticket})).unwrap_err().code(), "not_found");
        let after = fs::read(&path).unwrap();
        assert_eq!(hasher.hash_one(&after), hash);
        assert_eq!(after, before);
        assert_eq!(app.session.revision(), revision);
        assert_eq!(encode_documents(app.session.snapshot().unwrap()).unwrap(), documents);
        assert_eq!(app.session.inspect(), live_before);
        assert_eq!(headless.call("project.inspect", json!({})).unwrap(), headless_before);

        let stale = live(&mut app, json!({"action":"start"}));
        for _ in 0..32 {
            app.poll_remote_check(&ctx);
        }
        assert!(!app.remote_check.queue.busy());
        // The worker is idle, but the uncollected ticket still owns its result slot. A refused
        // caller may not own it, so the message must not tell it to collect or cancel the job.
        let neutral_busy = "A design check is already running or waiting to be collected; retry later";
        let (blocking, reply) = blocking_request(&app);
        app.start_remote_check(&ctx, blocking, false);
        let held = reply.try_recv().unwrap();
        assert_eq!(held["code"], "busy");
        assert_eq!(held["error"], neutral_busy);
        app.session.apply(pcbcraft_engine::PLACE_RESISTOR, &json!({"x_nm":20000000,"y_nm":0,"expected_revision":revision})).unwrap();
        assert_eq!(live(&mut app, json!({"action":"poll","job":stale["result"]["job"]}))["code"], "stale_revision");

        let (blocking, reply) = blocking_request(&app);
        app.start_remote_check(&ctx, blocking, false);
        // Another caller's blocking check holds the queue without a ticket: a second blocking
        // caller keeps the plain retry message, and a ticketed start is refused neutrally.
        let (second, second_reply) = blocking_request(&app);
        app.start_remote_check(&ctx, second, false);
        let queued = second_reply.try_recv().unwrap();
        assert_eq!(queued["code"], "busy");
        assert_eq!(queued["error"], "A design check is already running; retry after it completes");
        let ticketed = live(&mut app, json!({"action":"start"}));
        assert_eq!(ticketed["code"], "busy");
        assert_eq!(ticketed["error"], neutral_busy);
        for _ in 0..32 {
            app.poll_remote_check(&ctx);
        }
        assert_eq!(reply.try_recv().unwrap()["result"]["revision"], app.session.revision());

        let revoked = live(&mut app, json!({"action":"start"}));
        app.live_control.as_ref().unwrap().next_generation();
        assert_eq!(live(&mut app, json!({"action":"poll","job":revoked["result"]["job"]}))["code"], "not_found");
        app.poll_remote_check(&ctx);
        assert!(!app.remote_check.queue.busy());
    }
}
