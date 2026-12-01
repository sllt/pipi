#![forbid(unsafe_code)]

//! Declarative supervised background daemons (`RuntimeRegistry::add_daemon`), aligned with
//! Go `pi.AddWorker` semantics (`Fatal` / `Restart` / `Degrade`, `wait_ready`, `required`,
//! exponential backoff with full jitter, `healthy_reset_after`, and sliding-window budgets).

use std::{
    collections::VecDeque,
    future::Future,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use rand::{rng, Rng};
use taozi::prelude::*;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::{app::AppContext, runtime::FatalTrigger, Result};

pub(crate) type BoxedDaemonFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;
pub(crate) type DaemonFactory = Arc<dyn Fn(DaemonContext) -> BoxedDaemonFuture + Send + Sync>;

/// Supervision recovery policy for a background daemon registered via `RuntimeRegistry::add_daemon`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SupervisionMode {
    /// Do not retry on abnormal exit or panic; immediately trigger graceful application shutdown
    /// and surface a fatal error from `boot::start`.
    #[default]
    Fatal,
    /// Restart with exponential backoff + full jitter. Exceeding `max_restarts` within
    /// `restart_window` escalates to fatal application shutdown.
    Restart,
    /// Restart up to `max_restarts` within `restart_window`, then stop retrying and mark the
    /// daemon `Degraded` without crashing the rest of the application.
    Degrade,
}

/// Configuration policy governing readiness, retries, and graceful shutdown for a daemon.
#[derive(Clone, Debug)]
pub struct DaemonPolicy {
    /// Supervision failure policy (`Fatal`, `Restart`, or `Degrade`).
    pub mode: SupervisionMode,
    /// When `true`, `/_readiness` returns `503` whenever this daemon is not ready, backing off,
    /// or degraded.
    pub required: bool,
    /// When `true`, startup waits until generation 1 calls [`DaemonContext::mark_ready`];
    /// exiting before calling `mark_ready` counts as an abnormal exit (`ExitedBeforeReady`).
    pub wait_ready: bool,
    /// Initial exponential backoff delay before restarting (default: `200ms`).
    pub backoff_initial: Duration,
    /// Upper bound for exponential backoff with full jitter (default: `30s`).
    pub backoff_max: Duration,
    /// Continuous healthy runtime required to reset consecutive backoff exponent (default: `60s`).
    /// Does not clear the sliding-window `restart_window` history.
    pub healthy_reset_after: Duration,
    /// Maximum restarts allowed inside `restart_window` (default: `5`).
    pub max_restarts: usize,
    /// Sliding time window for restart budget enforcement (default: `60s`).
    pub restart_window: Duration,
    /// Maximum graceful drain timeout during application shutdown (default: `10s`).
    pub shutdown_timeout: Duration,
}

impl Default for DaemonPolicy {
    fn default() -> Self {
        Self {
            mode: SupervisionMode::Fatal,
            required: false,
            wait_ready: false,
            backoff_initial: Duration::from_millis(200),
            backoff_max: Duration::from_secs(30),
            healthy_reset_after: Duration::from_secs(60),
            max_restarts: 5,
            restart_window: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(10),
        }
    }
}

impl DaemonPolicy {
    /// Creates a new policy with default settings (`SupervisionMode::Fatal`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the supervision recovery mode.
    #[must_use]
    pub const fn mode(mut self, mode: SupervisionMode) -> Self {
        self.mode = mode;
        self
    }

    /// Marks whether this daemon gates `/_readiness`.
    #[must_use]
    pub const fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Marks whether startup must await [`DaemonContext::mark_ready`].
    #[must_use]
    pub const fn wait_ready(mut self, wait_ready: bool) -> Self {
        self.wait_ready = wait_ready;
        self
    }

    /// Sets the initial restart backoff duration.
    #[must_use]
    pub const fn backoff_initial(mut self, delay: Duration) -> Self {
        self.backoff_initial = delay;
        self
    }

    /// Sets the maximum restart backoff duration.
    #[must_use]
    pub const fn backoff_max(mut self, delay: Duration) -> Self {
        self.backoff_max = delay;
        self
    }

    /// Sets the stable duration after which consecutive backoff exponent resets.
    #[must_use]
    pub const fn healthy_reset_after(mut self, duration: Duration) -> Self {
        self.healthy_reset_after = duration;
        self
    }

    /// Sets the sliding-window maximum restart count.
    #[must_use]
    pub const fn max_restarts(mut self, max_restarts: usize) -> Self {
        self.max_restarts = max_restarts;
        self
    }

    /// Sets the sliding-window duration for `max_restarts`.
    #[must_use]
    pub const fn restart_window(mut self, window: Duration) -> Self {
        self.restart_window = window;
        self
    }

    /// Sets the graceful drain deadline for this daemon on shutdown.
    #[must_use]
    pub const fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }
}

/// Shared readiness & observability slot for a registered daemon.
#[derive(Debug)]
pub(crate) struct DaemonStatusSlot {
    pub(crate) name: String,
    pub(crate) required: bool,
    ready: AtomicBool,
    degraded: AtomicBool,
    generation: AtomicU64,
    restarts: AtomicU64,
}

impl DaemonStatusSlot {
    pub(crate) fn new(name: String, required: bool, initially_ready: bool) -> Self {
        Self {
            name,
            required,
            ready: AtomicBool::new(initially_ready),
            degraded: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    #[inline]
    pub(crate) fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn set_degraded(&self, degraded: bool) {
        self.degraded.store(degraded, Ordering::Release);
    }

    #[inline]
    pub(crate) fn set_generation(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
    }

    #[inline]
    pub(crate) fn record_restart(&self) {
        self.restarts.fetch_add(1, Ordering::AcqRel);
    }
}

/// Execution context passed to each generation of a supervised background daemon.
#[derive(Clone)]
pub struct DaemonContext {
    name: String,
    generation: u64,
    app_context: AppContext,
    cancel: CancellationToken,
    gen_ready: Arc<AtomicBool>,
    status_slot: Arc<DaemonStatusSlot>,
    runner_pid: ActorPid<DaemonRunnerActor>,
}

impl DaemonContext {
    /// Returns the daemon's registered name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the 1-based generation number of this daemon invocation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns a reference to the application [`AppContext`].
    #[must_use]
    pub const fn app_context(&self) -> &AppContext {
        &self.app_context
    }

    /// Returns the cancellation token fired when this daemon generation should exit gracefully.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Returns `true` if cancellation has been requested for this daemon generation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves once graceful cancellation is requested for this daemon generation.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Signals that this daemon generation has completed initialization and is ready to serve.
    ///
    /// Required when `DaemonPolicy::wait_ready` or `DaemonPolicy::required` is enabled.
    pub fn mark_ready(&self) {
        if !self.gen_ready.swap(true, Ordering::AcqRel) {
            self.status_slot.set_ready(true);
            let _ = self.runner_pid.send(GenerationMarkedReady {
                generation: self.generation,
            });
        }
    }
}

enum DaemonExitOutcome {
    Clean,
    Failed(String),
    Panicked(String),
}

struct StartGeneration;

struct GenerationMarkedReady {
    generation: u64,
}

struct GenerationExited {
    generation: u64,
    outcome: DaemonExitOutcome,
}

struct BeginDaemonDrain;

/// Supervised Taozi actor managing a single background daemon's generations, backoff, and drain.
pub(crate) struct DaemonRunnerActor {
    name: String,
    policy: DaemonPolicy,
    factory: DaemonFactory,
    app_context: AppContext,
    fatal_trigger: FatalTrigger,
    status_slot: Arc<DaemonStatusSlot>,
    generation: u64,
    backoff_step: u32,
    restart_history: VecDeque<Instant>,
    started_at: Option<Instant>,
    gen_ready: Arc<AtomicBool>,
    current_cancel: Option<CancellationToken>,
    running: Arc<AtomicBool>,
    shutting_down: bool,
    pending_timer: Option<TimerRef>,
    wait_ready_tx: Option<oneshot::Sender<std::result::Result<(), String>>>,
    drained: Arc<Notify>,
}

impl DaemonRunnerActor {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        name: String,
        policy: DaemonPolicy,
        factory: DaemonFactory,
        app_context: AppContext,
        fatal_trigger: FatalTrigger,
        status_slot: Arc<DaemonStatusSlot>,
        running: Arc<AtomicBool>,
        drained: Arc<Notify>,
        wait_ready_tx: Option<oneshot::Sender<std::result::Result<(), String>>>,
    ) -> Self {
        Self {
            name,
            policy,
            factory,
            app_context,
            fatal_trigger,
            status_slot,
            generation: 0,
            backoff_step: 0,
            restart_history: VecDeque::new(),
            started_at: None,
            gen_ready: Arc::new(AtomicBool::new(false)),
            current_cancel: None,
            running,
            shutting_down: false,
            pending_timer: None,
            wait_ready_tx,
            drained,
        }
    }

    fn launch_generation(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        if self.shutting_down {
            return;
        }
        self.pending_timer = None;
        self.generation = self.generation.saturating_add(1);
        let gen = self.generation;
        self.status_slot.set_generation(gen);
        self.started_at = Some(Instant::now());

        let initially_ready = !self.policy.wait_ready;
        let gen_ready = Arc::new(AtomicBool::new(initially_ready));
        self.gen_ready = Arc::clone(&gen_ready);
        self.status_slot.set_ready(initially_ready);
        if initially_ready {
            if let Some(tx) = self.wait_ready_tx.take() {
                let _ = tx.send(Ok(()));
            }
        }

        let cancel = CancellationToken::new();
        self.current_cancel = Some(cancel.clone());
        self.running.store(true, Ordering::Release);

        let runner_pid = ctx.self_pid();
        let daemon_ctx = DaemonContext {
            name: self.name.clone(),
            generation: gen,
            app_context: self.app_context.clone(),
            cancel,
            gen_ready,
            status_slot: Arc::clone(&self.status_slot),
            runner_pid: runner_pid.clone(),
        };

        let factory = Arc::clone(&self.factory);
        let name = self.name.clone();
        let running_flag = Arc::clone(&self.running);
        let drained_notify = Arc::clone(&self.drained);

        tokio::spawn(async move {
            let fut = factory(daemon_ctx);
            let outcome = match AssertUnwindSafe(fut).catch_unwind().await {
                Ok(Ok(())) => DaemonExitOutcome::Clean,
                Ok(Err(err)) => DaemonExitOutcome::Failed(err.to_string()),
                Err(payload) => DaemonExitOutcome::Panicked(panic_payload_to_string(&*payload)),
            };
            if runner_pid
                .send(GenerationExited {
                    generation: gen,
                    outcome,
                })
                .is_err()
            {
                tracing::debug!(daemon = %name, generation = gen, "daemon runner stopped before exit report");
                running_flag.store(false, Ordering::Release);
                drained_notify.notify_waiters();
            }
        });
    }

    fn compute_backoff_delay(&mut self) -> Duration {
        let base_ms = u64::try_from(self.policy.backoff_initial.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let max_ms = u64::try_from(self.policy.backoff_max.as_millis())
            .unwrap_or(u64::MAX)
            .max(base_ms);
        let factor = 1u64
            .checked_shl(self.backoff_step.min(30))
            .unwrap_or(u64::MAX);
        let cap_ms = base_ms.saturating_mul(factor).min(max_ms);
        self.backoff_step = self.backoff_step.saturating_add(1);
        if cap_ms <= 1 {
            return Duration::from_millis(cap_ms);
        }
        // Full jitter within [base_ms.min(cap_ms) / 2, cap_ms] so restarts stay bounded and jittered.
        let low = (cap_ms / 4).max(1);
        let jittered = rng().random_range(low..=cap_ms);
        Duration::from_millis(jittered)
    }

    fn handle_abnormal_exit(&mut self, reason: String, ctx: &mut ActorCtx<'_, Self>) {
        self.status_slot.set_ready(false);

        if let Some(tx) = self.wait_ready_tx.take() {
            let _ = tx.send(Err(format!(
                "daemon `{}` failed before ready: {reason}",
                self.name
            )));
            return;
        }

        if let Some(started) = self.started_at {
            if started.elapsed() >= self.policy.healthy_reset_after {
                self.backoff_step = 0;
            }
        }

        match self.policy.mode {
            SupervisionMode::Fatal => {
                tracing::error!(daemon = %self.name, reason = %reason, "fatal daemon exited; triggering shutdown");
                self.fatal_trigger
                    .trigger(format!("fatal daemon `{}` exited: {reason}", self.name));
            }
            SupervisionMode::Restart | SupervisionMode::Degrade => {
                let now = Instant::now();
                let window = self.policy.restart_window;
                while let Some(&oldest) = self.restart_history.front() {
                    if now.saturating_duration_since(oldest) > window {
                        self.restart_history.pop_front();
                    } else {
                        break;
                    }
                }

                if self.restart_history.len() >= self.policy.max_restarts {
                    if self.policy.mode == SupervisionMode::Restart {
                        tracing::error!(
                            daemon = %self.name,
                            max_restarts = self.policy.max_restarts,
                            reason = %reason,
                            "daemon exceeded restart budget; escalating to fatal shutdown"
                        );
                        self.fatal_trigger.trigger(format!(
                            "daemon `{}` exceeded restart budget ({} in {:?}): {reason}",
                            self.name, self.policy.max_restarts, self.policy.restart_window
                        ));
                    } else {
                        tracing::error!(
                            daemon = %self.name,
                            max_restarts = self.policy.max_restarts,
                            reason = %reason,
                            "daemon exceeded restart budget; transitioning to Degraded state"
                        );
                        self.status_slot.set_degraded(true);
                    }
                    return;
                }

                self.restart_history.push_back(now);
                self.status_slot.record_restart();
                let delay = self.compute_backoff_delay();
                tracing::warn!(
                    daemon = %self.name,
                    generation = self.generation,
                    delay_ms = delay.as_millis(),
                    reason = %reason,
                    "scheduling supervised daemon restart"
                );
                if let Ok(timer) = ctx.send_after(delay, StartGeneration) {
                    self.pending_timer = Some(timer);
                }
            }
        }
    }
}

impl Actor for DaemonRunnerActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        let _ = ctx.self_pid().send(StartGeneration);
        Ok(())
    }

    fn on_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        self.shutting_down = true;
        if let Some(timer) = self.pending_timer.take() {
            timer.cancel();
        }
        if let Some(cancel) = self.current_cancel.take() {
            cancel.cancel();
        }
        if let Some(tx) = self.wait_ready_tx.take() {
            let _ = tx.send(Err(format!("daemon `{}` stopped before ready", self.name)));
        }
    }
}

impl Message<StartGeneration> for DaemonRunnerActor {
    type Reply = ();

    fn handle(&mut self, _msg: StartGeneration, ctx: &mut Context<'_, Self, Self::Reply>) {
        self.launch_generation(ctx);
    }
}

impl Message<GenerationMarkedReady> for DaemonRunnerActor {
    type Reply = ();

    fn handle(&mut self, msg: GenerationMarkedReady, _ctx: &mut Context<'_, Self, Self::Reply>) {
        if msg.generation == self.generation && !self.shutting_down {
            self.status_slot.set_ready(true);
            if let Some(tx) = self.wait_ready_tx.take() {
                let _ = tx.send(Ok(()));
            }
        }
    }
}

impl Message<GenerationExited> for DaemonRunnerActor {
    type Reply = ();

    fn handle(&mut self, msg: GenerationExited, ctx: &mut Context<'_, Self, Self::Reply>) {
        if msg.generation != self.generation {
            return;
        }
        self.running.store(false, Ordering::Release);
        self.current_cancel = None;

        if self.shutting_down {
            self.drained.notify_waiters();
            return;
        }

        let exited_before_ready = self.policy.wait_ready && !self.gen_ready.load(Ordering::Acquire);

        match msg.outcome {
            DaemonExitOutcome::Clean if !exited_before_ready => {
                tracing::info!(
                    daemon = %self.name,
                    generation = self.generation,
                    "daemon exited cleanly"
                );
                self.drained.notify_waiters();
            }
            DaemonExitOutcome::Clean => {
                self.handle_abnormal_exit(
                    "daemon exited cleanly before calling mark_ready()".to_string(),
                    ctx,
                );
            }
            DaemonExitOutcome::Failed(err) => {
                self.handle_abnormal_exit(err, ctx);
            }
            DaemonExitOutcome::Panicked(panic_msg) => {
                self.handle_abnormal_exit(format!("panicked: {panic_msg}"), ctx);
            }
        }
    }
}

impl Message<BeginDaemonDrain> for DaemonRunnerActor {
    type Reply = ();

    fn handle(&mut self, _msg: BeginDaemonDrain, _ctx: &mut Context<'_, Self, Self::Reply>) {
        self.shutting_down = true;
        self.status_slot.set_ready(false);
        if let Some(timer) = self.pending_timer.take() {
            timer.cancel();
        }
        if let Some(cancel) = self.current_cancel.as_ref() {
            cancel.cancel();
        }
        if !self.running.load(Ordering::Acquire) {
            self.drained.notify_waiters();
        }
    }
}

/// Handle stored by [`crate::runtime::RuntimeKernel`] to cancel and drain a daemon in Phase 2.
pub(crate) struct DaemonDrainHandle {
    pub(crate) name: String,
    pub(crate) runner: ActorPid<DaemonRunnerActor>,
    pub(crate) running: Arc<AtomicBool>,
    pub(crate) drained: Arc<Notify>,
    pub(crate) shutdown_timeout: Duration,
}

impl DaemonDrainHandle {
    pub(crate) async fn drain(&self, budget: Duration) {
        let _ = self.runner.send(BeginDaemonDrain);
        let timeout = self.shutdown_timeout.min(budget);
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
            tracing::warn!(
                daemon = %self.name,
                timeout_ms = timeout.as_millis(),
                "daemon graceful drain timed out"
            );
        }
    }
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}
