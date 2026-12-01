#![forbid(unsafe_code)]

//! Bounded CPU / Argon2 compute gate (`"pipi/compute"`).
//!
//! Enforces strict concurrency limits, bounded waiting queue capacity, password input size
//! limits, and **cancellation-safe permit accounting**: dropping a caller's future never
//! releases a blocking-pool concurrency permit while the underlying `spawn_blocking` task
//! is still executing on an OS thread.

use std::{
    any::Any,
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use taozi::prelude::*;
use tokio::sync::Notify;

use crate::{config::ComputeGateConfig, environment::Environment, Error, Result};

type BoxedComputeFn = Box<dyn FnOnce() -> Result<Box<dyn Any + Send>> + Send + 'static>;
type BoxedComputeValue = Box<dyn Any + Send>;

struct PendingComputeOp {
    op: BoxedComputeFn,
    ticket: Option<ReplyTicket<BoxedComputeValue, Error>>,
    _outstanding: OutstandingGuard,
}

struct OutstandingGuard {
    outstanding: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl OutstandingGuard {
    fn acquire(outstanding: Arc<AtomicUsize>, drained: Arc<Notify>) -> Self {
        outstanding.fetch_add(1, Ordering::AcqRel);
        Self {
            outstanding,
            drained,
        }
    }
}

impl Drop for OutstandingGuard {
    fn drop(&mut self) {
        if self.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }
}

struct RunCompute {
    op: BoxedComputeFn,
}

struct SealCompute;

/// Taozi actor implementing the `"pipi/compute"` concurrency and queue gate.
pub(crate) struct ComputeGateActor {
    max_concurrency: usize,
    max_pending: usize,
    in_flight: usize,
    sealed: bool,
    waiting: VecDeque<PendingComputeOp>,
    outstanding: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl ComputeGateActor {
    pub(crate) fn new(
        max_concurrency: usize,
        max_pending: usize,
        outstanding: Arc<AtomicUsize>,
        drained: Arc<Notify>,
    ) -> Self {
        Self {
            max_concurrency: max_concurrency.max(1),
            max_pending: max_pending.max(1),
            in_flight: 0,
            sealed: false,
            waiting: VecDeque::new(),
            outstanding,
            drained,
        }
    }

    fn dispatch_next(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        while self.in_flight < self.max_concurrency {
            let Some(pending) = self.waiting.pop_front() else {
                break;
            };
            self.in_flight += 1;

            let PendingComputeOp {
                op,
                ticket,
                _outstanding,
            } = pending;

            // Keep `_outstanding` alive inside `spawn_blocking` so it only decrements once the
            // blocking OS thread actually exits, even if the HTTP caller drops its future early.
            let fut = async move {
                let join = tokio::task::spawn_blocking(move || {
                    let _guard = _outstanding;
                    op()
                })
                .await;
                (join, ticket)
            };

            if let Err(cap) = ctx.pipe(fut, |actor, (join, ticket), ctx| {
                actor.in_flight = actor.in_flight.saturating_sub(1);
                if let Some(ticket) = ticket {
                    match join {
                        Ok(Ok(val)) => ticket.reply(val),
                        Ok(Err(err)) => ticket.reject(err),
                        Err(join_err) => ticket.reject(Error::TaskJoinError(join_err)),
                    }
                }
                actor.dispatch_next(ctx);
            }) {
                self.in_flight = self.in_flight.saturating_sub(1);
                tracing::error!(error = %cap, "compute gate pipe quota exhausted");
                break;
            }
        }
    }
}

impl Actor for ComputeGateActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;
}

impl Message<RunCompute> for ComputeGateActor {
    type Reply = ReplyOutcome<BoxedComputeValue, Error>;

    fn handle(&mut self, msg: RunCompute, ctx: &mut Context<'_, Self, Self::Reply>) -> Self::Reply {
        if self.sealed {
            return ReplyOutcome::reject(Error::ServiceUnavailable(
                "compute gate is shutting down".to_string(),
            ));
        }

        // Enforce exact bounded pending queue capacity while in-flight slots are saturated.
        if self.in_flight >= self.max_concurrency && self.waiting.len() >= self.max_pending {
            return ReplyOutcome::reject(Error::Overloaded(
                "compute gate pending queue is full".to_string(),
            ));
        }

        let (outcome, ticket) = ctx.defer();
        let guard =
            OutstandingGuard::acquire(Arc::clone(&self.outstanding), Arc::clone(&self.drained));
        self.waiting.push_back(PendingComputeOp {
            op: msg.op,
            ticket,
            _outstanding: guard,
        });
        self.dispatch_next(ctx);
        outcome
    }
}

impl Message<SealCompute> for ComputeGateActor {
    type Reply = ();

    fn handle(&mut self, _msg: SealCompute, _ctx: &mut Context<'_, Self, Self::Reply>) {
        self.sealed = true;
    }
}

/// Public handle to the bounded `"pipi/compute"` gate.
#[derive(Clone)]
pub struct ComputeHandle {
    gate: ActorRef<ComputeGateActor>,
    max_password_bytes: usize,
    accepting: Arc<AtomicBool>,
    outstanding: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl std::fmt::Debug for ComputeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComputeHandle")
            .field("max_password_bytes", &self.max_password_bytes)
            .field("accepting", &self.accepting.load(Ordering::Acquire))
            .field("outstanding", &self.outstanding.load(Ordering::Acquire))
            .finish()
    }
}

impl ComputeHandle {
    pub(crate) fn new(
        gate: ActorRef<ComputeGateActor>,
        max_password_bytes: usize,
        outstanding: Arc<AtomicUsize>,
        drained: Arc<Notify>,
    ) -> Self {
        Self {
            gate,
            max_password_bytes,
            accepting: Arc::new(AtomicBool::new(true)),
            outstanding,
            drained,
        }
    }

    pub(crate) fn resolve_limits(
        environment: &Environment,
        cfg: &ComputeGateConfig,
    ) -> (usize, usize, usize) {
        let default_concurrency = if matches!(environment, Environment::Test) {
            1
        } else {
            let cpus = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
            (cpus / 2).max(1)
        };
        let max_concurrency = cfg.max_concurrency.unwrap_or(default_concurrency).max(1);
        let max_pending = cfg.max_pending.max(1);
        let max_password_bytes = cfg.max_password_bytes.max(1);
        (max_concurrency, max_pending, max_password_bytes)
    }

    /// Returns the maximum permitted password byte length enforced by [`Self::hash_password`]
    /// and [`Self::verify_password`].
    #[must_use]
    pub const fn max_password_bytes(&self) -> usize {
        self.max_password_bytes
    }

    /// Returns the number of currently queued or executing compute operations.
    #[must_use]
    pub fn outstanding_count(&self) -> usize {
        self.outstanding.load(Ordering::Acquire)
    }

    /// Executes a CPU-intensive closure through the bounded blocking compute gate.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Overloaded`] if the pending queue is full, [`Error::ServiceUnavailable`]
    /// if the runtime is shutting down, or the closure's own error.
    pub async fn run_blocking<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(Error::ServiceUnavailable(
                "compute gate is shutting down".to_string(),
            ));
        }
        let boxed: BoxedComputeFn = Box::new(move || Ok(Box::new(op()?) as BoxedComputeValue));
        let raw = self
            .gate
            .call(RunCompute { op: boxed })
            .await
            .map_err(Error::from_call_error)?;
        raw.downcast::<T>()
            .map(|b| *b)
            .map_err(|_| Error::Message("compute gate type downcast mismatch".to_string()))
    }

    /// Hashes a password with Argon2id on the bounded compute gate.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BadRequest`] when `pass` exceeds `max_password_bytes`,
    /// [`Error::Overloaded`] when the compute queue is saturated, or [`Error::Hash`] on failure.
    pub async fn hash_password(&self, pass: &str) -> Result<String> {
        self.validate_password_len(pass)?;
        let owned = pass.to_owned();
        self.run_blocking(move || crate::hash::hash_password(&owned))
            .await
    }

    /// Verifies a plain password against an Argon2id hash on the bounded compute gate.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BadRequest`] when `pass` exceeds `max_password_bytes` or
    /// [`Error::Overloaded`] when the compute queue is saturated.
    pub async fn verify_password(&self, pass: &str, hashed_password: &str) -> Result<bool> {
        self.validate_password_len(pass)?;
        let pass_owned = pass.to_owned();
        let hash_owned = hashed_password.to_owned();
        self.run_blocking(move || Ok(crate::hash::verify_password(&pass_owned, &hash_owned)))
            .await
    }

    fn validate_password_len(&self, pass: &str) -> Result<()> {
        if pass.len() > self.max_password_bytes {
            return Err(Error::BadRequest(format!(
                "password exceeds maximum allowed length of {} bytes",
                self.max_password_bytes
            )));
        }
        Ok(())
    }

    /// Seals new submissions and drains already-accepted compute jobs within `timeout`.
    pub(crate) async fn drain(&self, timeout: Duration) {
        self.accepting.store(false, Ordering::Release);
        let _ = self.gate.send(SealCompute);

        let wait_zero = async {
            loop {
                let notified = self.drained.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.outstanding.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        };

        if tokio::time::timeout(timeout, wait_zero).await.is_err() {
            tracing::warn!(
                remaining = self.outstanding.load(Ordering::Acquire),
                "compute gate drain timed out with tasks still running"
            );
        }
    }
}
