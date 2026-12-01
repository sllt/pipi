#![forbid(unsafe_code)]

//! Bounded in-process `WorkerMode::BackgroundAsync` worker pool (`"pipi/async_jobs"`).
//!
//! Replaces unbounded `tokio::spawn` with supervised `AsyncJobWorkerActor` slots using
//! bounded mailboxes, `Strategy::OneForOne`, and `MailboxRestartPolicy::PreserveRef` so a
//! panic in one background job isolates cleanly without losing sibling queued jobs.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use taozi::prelude::*;
use tokio::sync::Notify;

use crate::{config::AsyncJobsConfig, environment::Environment, Error, Result};

pub(crate) type BoxedAsyncJobFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;

struct JobCountGuard {
    worker_name: String,
    started: bool,
    rejected_before_enqueue: bool,
    pending: Arc<AtomicUsize>,
    slot_freed: Arc<Notify>,
    drained: Arc<Notify>,
}

impl JobCountGuard {
    fn acquire(
        worker_name: String,
        pending: Arc<AtomicUsize>,
        slot_freed: Arc<Notify>,
        drained: Arc<Notify>,
    ) -> Self {
        pending.fetch_add(1, Ordering::AcqRel);
        Self {
            worker_name,
            started: false,
            rejected_before_enqueue: false,
            pending,
            slot_freed,
            drained,
        }
    }

    fn mark_started(&mut self) {
        self.started = true;
    }

    fn disarm_rejected(mut self) {
        self.rejected_before_enqueue = true;
    }
}

impl Drop for JobCountGuard {
    fn drop(&mut self) {
        if !self.started && !self.rejected_before_enqueue {
            tracing::warn!(
                worker = %self.worker_name,
                "undelivered in-process async job dropped during shutdown"
            );
        }
        let prev = self.pending.fetch_sub(1, Ordering::AcqRel);
        self.slot_freed.notify_waiters();
        if prev == 1 {
            self.drained.notify_waiters();
        }
    }
}

struct RunAsyncJob {
    worker_name: String,
    task: BoxedAsyncJobFuture,
    guard: JobCountGuard,
}

/// Supervised worker actor processing queued in-process async jobs sequentially on Tokio.
pub(crate) struct AsyncJobWorkerActor;

impl Actor for AsyncJobWorkerActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;
}

impl AsyncMessage<RunAsyncJob> for AsyncJobWorkerActor {
    type Reply = ();

    async fn handle_async(
        &mut self,
        mut msg: RunAsyncJob,
        _ctx: &mut AsyncContext<Self, Self::Reply>,
    ) {
        msg.guard.mark_started();
        if let Err(err) = msg.task.await {
            tracing::error!(
                worker = %msg.worker_name,
                err = %err,
                "in-process async worker failed to perform job"
            );
        }
    }
}

/// Supervisor actor owning `N` supervised [`AsyncJobWorkerActor`] slots under `"pipi/async_jobs"`.
pub(crate) struct AsyncJobPoolActor {
    concurrency: usize,
    mailbox_capacity: usize,
    worker_refs: Arc<std::sync::Mutex<Vec<ActorRef<AsyncJobWorkerActor>>>>,
}

impl AsyncJobPoolActor {
    pub(crate) fn new(
        concurrency: usize,
        mailbox_capacity: usize,
        worker_refs: Arc<std::sync::Mutex<Vec<ActorRef<AsyncJobWorkerActor>>>>,
    ) -> Self {
        Self {
            concurrency: concurrency.max(1),
            mailbox_capacity: mailbox_capacity.max(1),
            worker_refs,
        }
    }
}

impl Actor for AsyncJobPoolActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = String;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        ctx.set_strategy(Strategy::OneForOne, 64, Duration::from_secs(10));
        let mut refs = Vec::with_capacity(self.concurrency);
        let base_path = ctx.path().unwrap_or("pipi/async_jobs").to_string();

        for slot in 0..self.concurrency {
            let name = format!("w_{slot}");
            ctx.spawn_child(
                || AsyncJobWorkerActor,
                SpawnOptions::new()
                    .with_name(name.clone())
                    .with_mailbox_capacity(self.mailbox_capacity)
                    .with_restart_policy(RestartPolicy::Permanent)
                    .with_mailbox_restart_policy(MailboxRestartPolicy::PreserveRef),
            )
            .map_err(|err| format!("failed to spawn async job worker `{name}`: {err}"))?;

            let wref = ctx
                .actor_ref::<AsyncJobWorkerActor>(&format!("{base_path}/{name}"))
                .map_err(|err| format!("invalid async worker path `{base_path}/{name}`: {err}"))?;
            refs.push(wref);
        }

        let mut guard = self
            .worker_refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = refs;
        Ok(())
    }
}

/// Handle to submit and drain bounded in-process `BackgroundAsync` jobs.
#[derive(Clone)]
pub struct AsyncJobHandle {
    workers: Arc<Vec<ActorRef<AsyncJobWorkerActor>>>,
    rr_cursor: Arc<AtomicUsize>,
    accepting: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    slot_freed: Arc<Notify>,
    drained: Arc<Notify>,
}

impl std::fmt::Debug for AsyncJobHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncJobHandle")
            .field("workers", &self.workers.len())
            .field("accepting", &self.accepting.load(Ordering::Acquire))
            .field("pending", &self.pending.load(Ordering::Acquire))
            .finish()
    }
}

impl AsyncJobHandle {
    pub(crate) fn new(workers: Vec<ActorRef<AsyncJobWorkerActor>>) -> Self {
        Self {
            workers: Arc::new(workers),
            rr_cursor: Arc::new(AtomicUsize::new(0)),
            accepting: Arc::new(AtomicBool::new(true)),
            pending: Arc::new(AtomicUsize::new(0)),
            slot_freed: Arc::new(Notify::new()),
            drained: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn resolve_limits(
        environment: &Environment,
        cfg: &AsyncJobsConfig,
    ) -> (usize, usize) {
        let default_concurrency = if matches!(environment, Environment::Test) {
            1
        } else {
            std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
        };
        (
            cfg.concurrency.unwrap_or(default_concurrency).max(1),
            cfg.mailbox_capacity.max(1),
        )
    }

    /// Returns the number of queued + in-flight async jobs.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// Non-blocking round-robin submission across all bounded worker mailboxes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Overloaded`] if every worker mailbox is currently full, or
    /// [`Error::ServiceUnavailable`] if the runtime is shutting down.
    pub fn submit<F>(&self, worker_name: impl Into<String>, fut: F) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.submit_boxed(worker_name.into(), Box::pin(fut))
    }

    pub(crate) fn submit_boxed(
        &self,
        worker_name: String,
        task: BoxedAsyncJobFuture,
    ) -> Result<()> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(Error::ServiceUnavailable(
                "in-process async worker pool is shutting down".to_string(),
            ));
        }
        let guard = JobCountGuard::acquire(
            worker_name.clone(),
            Arc::clone(&self.pending),
            Arc::clone(&self.slot_freed),
            Arc::clone(&self.drained),
        );
        let msg = RunAsyncJob {
            worker_name,
            task,
            guard,
        };
        match self.try_enqueue_round_robin(msg) {
            Ok(()) => Ok(()),
            Err(SendError::MailboxFull(rejected)) => {
                let name = rejected.worker_name.clone();
                rejected.guard.disarm_rejected();
                Err(Error::Overloaded(format!(
                    "in-process async worker pool is full for `{name}`"
                )))
            }
            Err(err) => {
                let inner = err.into_inner();
                inner.guard.disarm_rejected();
                Err(Error::ServiceUnavailable(
                    "in-process async worker pool unavailable".to_string(),
                ))
            }
        }
    }

    /// Backpressure-aware submission waiting up to `timeout` for mailbox space when full.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Overloaded`] if `timeout` elapses while all mailboxes remain full,
    /// or [`Error::ServiceUnavailable`] if the runtime is shutting down.
    pub async fn submit_wait<F>(
        &self,
        worker_name: impl Into<String>,
        fut: F,
        timeout: Duration,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.submit_wait_boxed(worker_name.into(), Box::pin(fut), timeout)
            .await
    }

    pub(crate) async fn submit_wait_boxed(
        &self,
        worker_name: String,
        task: BoxedAsyncJobFuture,
        timeout: Duration,
    ) -> Result<()> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(Error::ServiceUnavailable(
                "in-process async worker pool is shutting down".to_string(),
            ));
        }

        let guard = JobCountGuard::acquire(
            worker_name.clone(),
            Arc::clone(&self.pending),
            Arc::clone(&self.slot_freed),
            Arc::clone(&self.drained),
        );
        let mut msg = RunAsyncJob {
            worker_name,
            task,
            guard,
        };

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if !self.accepting.load(Ordering::Acquire) {
                msg.guard.disarm_rejected();
                return Err(Error::ServiceUnavailable(
                    "in-process async worker pool is shutting down".to_string(),
                ));
            }

            let notified = self.slot_freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            match self.try_enqueue_round_robin(msg) {
                Ok(()) => return Ok(()),
                Err(SendError::MailboxFull(returned)) => {
                    msg = returned;
                }
                Err(err) => {
                    let inner = err.into_inner();
                    inner.guard.disarm_rejected();
                    return Err(Error::ServiceUnavailable(
                        "in-process async worker pool unavailable".to_string(),
                    ));
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                let name = msg.worker_name.clone();
                msg.guard.disarm_rejected();
                return Err(Error::Overloaded(format!(
                    "timed out waiting for async worker pool space for `{name}`"
                )));
            }

            if tokio::time::timeout(deadline.saturating_duration_since(now), notified)
                .await
                .is_err()
            {
                let name = msg.worker_name.clone();
                msg.guard.disarm_rejected();
                return Err(Error::Overloaded(format!(
                    "timed out waiting for async worker pool space for `{name}`"
                )));
            }
        }
    }

    fn try_enqueue_round_robin(
        &self,
        mut msg: RunAsyncJob,
    ) -> std::result::Result<(), SendError<RunAsyncJob>> {
        let count = self.workers.len();
        if count == 0 {
            return Err(SendError::Closed(msg));
        }
        let start = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % count;
        let mut last_err = None;
        for offset in 0..count {
            let idx = (start + offset) % count;
            match self.workers[idx].send_async(msg) {
                Ok(()) => return Ok(()),
                Err(SendError::MailboxFull(returned)) => {
                    msg = returned;
                    last_err = Some(());
                }
                Err(other) => return Err(other),
            }
        }
        let _ = last_err;
        Err(SendError::MailboxFull(msg))
    }

    /// Seals new submissions and awaits completion of all accepted async jobs within `timeout`.
    pub(crate) async fn drain(&self, timeout: Duration) {
        self.accepting.store(false, Ordering::Release);
        let wait_zero = async {
            loop {
                let notified = self.drained.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.pending.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        };

        if tokio::time::timeout(timeout, wait_zero).await.is_err() {
            tracing::warn!(
                remaining = self.pending.load(Ordering::Acquire),
                "in-process async job pool drain timed out"
            );
        }
    }
}
