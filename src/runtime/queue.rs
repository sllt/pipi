#![forbid(unsafe_code)]

//! Supervised persistent queue consumer (`"pipi/queue"`).
//!
//! Supervises [`crate::bgworker::Queue::run_with_token`] with per-generation child
//! `CancellationToken`s, exponential backoff restart on unexpected worker failure/panic,
//! Phase 1 poller freeze (`cancel`), and Phase 2 in-flight worker handle draining.

use std::{
    collections::VecDeque,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use taozi::prelude::*;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{bgworker::Queue, runtime::FatalTrigger};

const MAX_QUEUE_RESTARTS: usize = 5;
const QUEUE_RESTART_WINDOW: Duration = Duration::from_secs(60);

struct StartQueueGeneration;

struct QueueGenerationExited {
    generation: u64,
    error: Option<String>,
}

struct FreezeQueuePoller;

pub(crate) struct QueueSupervisorActor {
    queue: Arc<Queue>,
    tags: Vec<String>,
    fatal_trigger: FatalTrigger,
    generation: u64,
    backoff_step: u32,
    restart_history: VecDeque<Instant>,
    base_token: CancellationToken,
    current_token: Option<CancellationToken>,
    pending_timer: Option<TimerRef>,
    shutting_down: bool,
    running: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    drained: Arc<Notify>,
}

impl QueueSupervisorActor {
    pub(crate) fn new(
        queue: Arc<Queue>,
        tags: Vec<String>,
        fatal_trigger: FatalTrigger,
        running: Arc<AtomicBool>,
        ready: Arc<AtomicBool>,
        drained: Arc<Notify>,
    ) -> Self {
        Self {
            queue,
            tags,
            fatal_trigger,
            generation: 0,
            backoff_step: 0,
            restart_history: VecDeque::new(),
            base_token: CancellationToken::new(),
            current_token: None,
            pending_timer: None,
            shutting_down: false,
            running,
            ready,
            drained,
        }
    }

    fn launch(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        if self.shutting_down {
            return;
        }
        self.pending_timer = None;
        self.generation = self.generation.saturating_add(1);
        let gen = self.generation;
        let child_token = self.base_token.child_token();
        self.current_token = Some(child_token.clone());
        self.running.store(true, Ordering::Release);
        self.ready.store(true, Ordering::Release);

        let queue = Arc::clone(&self.queue);
        let tags = self.tags.clone();
        let self_pid = ctx.self_pid();
        let running = Arc::clone(&self.running);
        let drained = Arc::clone(&self.drained);

        tokio::spawn(async move {
            let fut = queue.run_with_token(&tags, &child_token);
            let error = match AssertUnwindSafe(fut).catch_unwind().await {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(_) => Some("persistent queue runner panicked".to_string()),
            };
            if self_pid
                .send(QueueGenerationExited {
                    generation: gen,
                    error,
                })
                .is_err()
            {
                running.store(false, Ordering::Release);
                drained.notify_waiters();
            }
        });
    }
}

impl Actor for QueueSupervisorActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        let _ = ctx.self_pid().send(StartQueueGeneration);
        Ok(())
    }

    fn on_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        self.shutting_down = true;
        self.ready.store(false, Ordering::Release);
        if let Some(timer) = self.pending_timer.take() {
            timer.cancel();
        }
        self.base_token.cancel();
        if let Some(token) = self.current_token.take() {
            token.cancel();
        }
    }
}

impl Message<StartQueueGeneration> for QueueSupervisorActor {
    type Reply = ();

    fn handle(&mut self, _msg: StartQueueGeneration, ctx: &mut Context<'_, Self, Self::Reply>) {
        self.launch(ctx);
    }
}

impl Message<FreezeQueuePoller> for QueueSupervisorActor {
    type Reply = ();

    fn handle(&mut self, _msg: FreezeQueuePoller, _ctx: &mut Context<'_, Self, Self::Reply>) {
        self.shutting_down = true;
        self.ready.store(false, Ordering::Release);
        if let Some(timer) = self.pending_timer.take() {
            timer.cancel();
        }
        self.base_token.cancel();
        if let Some(token) = self.current_token.as_ref() {
            token.cancel();
        }
        if !self.running.load(Ordering::Acquire) {
            self.drained.notify_waiters();
        }
    }
}

impl Message<QueueGenerationExited> for QueueSupervisorActor {
    type Reply = ();

    fn handle(&mut self, msg: QueueGenerationExited, ctx: &mut Context<'_, Self, Self::Reply>) {
        if msg.generation != self.generation {
            return;
        }
        self.running.store(false, Ordering::Release);
        self.current_token = None;

        if self.shutting_down {
            self.drained.notify_waiters();
            return;
        }

        let Some(err_msg) = msg.error else {
            self.drained.notify_waiters();
            return;
        };

        self.ready.store(false, Ordering::Release);
        let now = Instant::now();
        while let Some(&oldest) = self.restart_history.front() {
            if now.saturating_duration_since(oldest) > QUEUE_RESTART_WINDOW {
                self.restart_history.pop_front();
            } else {
                break;
            }
        }
        if self.restart_history.len() >= MAX_QUEUE_RESTARTS {
            tracing::error!(
                error = %err_msg,
                "persistent queue supervisor exceeded restart budget; triggering fatal shutdown"
            );
            self.fatal_trigger.trigger(format!(
                "queue supervisor exceeded restart budget: {err_msg}"
            ));
            return;
        }

        self.restart_history.push_back(now);
        let factor = 1u64.checked_shl(self.backoff_step.min(10)).unwrap_or(1024);
        let delay = Duration::from_millis(200u64.saturating_mul(factor).min(15_000));
        self.backoff_step = self.backoff_step.saturating_add(1);
        tracing::warn!(
            error = %err_msg,
            delay_ms = delay.as_millis(),
            "restarting persistent queue consumer after failure"
        );
        if let Ok(timer) = ctx.send_after(delay, StartQueueGeneration) {
            self.pending_timer = Some(timer);
        }
    }
}

/// Control handle to freeze polling in Phase 1 (`Quiescing`) and drain in-flight jobs in Phase 2.
pub(crate) struct QueueSupervisorHandle {
    supervisor: ActorPid<QueueSupervisorActor>,
    running: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    drained: Arc<Notify>,
}

impl QueueSupervisorHandle {
    pub(crate) fn new(
        supervisor: ActorPid<QueueSupervisorActor>,
        running: Arc<AtomicBool>,
        ready: Arc<AtomicBool>,
        drained: Arc<Notify>,
    ) -> Self {
        Self {
            supervisor,
            running,
            ready,
            drained,
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Phase 1 (`Quiescing`): immediately cancel polling tokens so no new persisted jobs are pulled.
    pub(crate) fn freeze_poller(&self) {
        let _ = self.supervisor.send(FreezeQueuePoller);
    }

    /// Phase 2 (`Draining`): await in-flight persistent queue workers to finish within `timeout`.
    pub(crate) async fn drain(&self, timeout: Duration) {
        self.freeze_poller();
        let wait_done = async {
            loop {
                let notified = self.drained.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.running.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(timeout, wait_done).await.is_err() {
            tracing::warn!("persistent queue worker drain timed out");
        }
    }
}
