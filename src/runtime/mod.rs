#![forbid(unsafe_code)]

//! Pipi × Taozi stateful supervision microkernel (`"pipi"` root supervision tree).
//!
//! Supervises five ordered child subtrees under [`PipiRootSupervisor`] (`"pipi"`):
//! 0. `"pipi/compute"` — bounded Argon2 / blocking CPU gate
//! 1. `"pipi/async_jobs"` — bounded `WorkerMode::BackgroundAsync` worker pool
//! 2. `"pipi/app"` — application `Shared` / `Pinned (!Send)` actors & supervised daemons
//! 3. `"pipi/queue"` — persistent queue consumer supervisor (when enabled)
//! 4. `"pipi/cron"` — actor-based overlap-safe Cron scheduler (when enabled)
//!
//! Graceful shutdown proceeds in three deterministic stages (`Quiescing` -> `Draining` ->
//! `TreeStopping`), stopping `PipiRootSupervisor` before calling `ActorSystem::shutdown` so
//! `taozi`'s strict reverse child teardown runs `cron -> queue -> app -> async_jobs -> compute`.

pub mod async_jobs;
pub mod compute;
pub mod cron;
pub mod daemon;
pub mod extractor;
pub mod queue;

use std::{
    collections::hash_map::DefaultHasher,
    future::Future,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use taozi::prelude::*;
use tokio::sync::{oneshot, Notify};

use crate::{
    app::{AppContext, Hooks},
    bgworker::Queue,
    config::RuntimeConfig,
    environment::Environment,
    scheduler::Scheduler,
    Error, Result,
};

pub use async_jobs::AsyncJobHandle;
pub use compute::ComputeHandle;
pub use cron::{CronContext, CronJobOptions, OverlapPolicy};
pub use daemon::{DaemonContext, DaemonPolicy, SupervisionMode};
pub use extractor::{ActorHandle, NamedActor};

use async_jobs::{AsyncJobPoolActor, AsyncJobWorkerActor};
use compute::ComputeGateActor;
use cron::{
    parse_cron_schedule, CronJobAction, CronJobSpec, CronSupervisorActor, CronSupervisorHandle,
    SubprocessJobSpec,
};
use daemon::{DaemonDrainHandle, DaemonRunnerActor, DaemonStatusSlot};
use queue::{QueueSupervisorActor, QueueSupervisorHandle};

/// Ordered lifecycle phase of the Pipi runtime kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecyclePhase {
    /// Application is bootstrapping resources and waiting for `wait_ready` daemons.
    Starting = 0,
    /// Application is healthy and accepting traffic.
    Ready = 1,
    /// Shutdown triggered: `/_readiness` returns `503`, triggers frozen, HTTP draining.
    Quiescing = 2,
    /// Accepted background work (cron, queue, daemons, async jobs, compute) is draining.
    Draining = 3,
    /// Root supervision tree is executing strict reverse teardown.
    TreeStopping = 4,
    /// ActorSystem and runtime kernel have fully terminated.
    Stopped = 5,
}

impl LifecyclePhase {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Starting,
            1 => Self::Ready,
            2 => Self::Quiescing,
            3 => Self::Draining,
            4 => Self::TreeStopping,
            _ => Self::Stopped,
        }
    }
}

/// Shared handle allowing daemons and supervisors to escalate unrecoverable faults into
/// graceful application shutdown.
#[derive(Clone)]
pub(crate) struct FatalTrigger {
    fatal_error: Arc<Mutex<Option<String>>>,
    shutdown_triggered: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

impl FatalTrigger {
    pub(crate) fn trigger(&self, reason: String) {
        {
            let mut guard = self
                .fatal_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(reason);
            }
        }
        if !self.shutdown_triggered.swap(true, Ordering::AcqRel) {
            self.shutdown_notify.notify_waiters();
        }
    }
}

type ExecOnRootFn =
    Box<dyn FnOnce(&mut ActorCtx<'_, PipiRootSupervisor>) -> Result<()> + Send + 'static>;
struct ExecOnRoot(ExecOnRootFn);

type ExecOnAppFn =
    Box<dyn FnOnce(&mut ActorCtx<'_, AppSupervisorActor>) -> Result<()> + Send + 'static>;
struct ExecOnApp(ExecOnAppFn);

/// Supervisor actor mounted at `"pipi/app"` owning user-registered `Shared`/`Pinned` actors
/// and supervised [`DaemonRunnerActor`]s.
pub(crate) struct AppSupervisorActor;

impl Actor for AppSupervisorActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        ctx.set_strategy(Strategy::OneForOne, 20, Duration::from_secs(60));
        Ok(())
    }
}

impl Message<ExecOnApp> for AppSupervisorActor {
    type Reply = Result<()>;

    fn handle(&mut self, msg: ExecOnApp, ctx: &mut Context<'_, Self, Self::Reply>) -> Self::Reply {
        (msg.0)(ctx)
    }
}

/// Top-level root supervisor actor mounted at `"pipi"`.
pub(crate) struct PipiRootSupervisor {
    compute_concurrency: usize,
    compute_pending: usize,
    compute_outstanding: Arc<AtomicUsize>,
    compute_drained: Arc<Notify>,
    async_concurrency: usize,
    async_mailbox_capacity: usize,
    async_worker_refs: Arc<Mutex<Vec<ActorRef<AsyncJobWorkerActor>>>>,
    app_sup_pid: Arc<Mutex<Option<ActorPid<AppSupervisorActor>>>>,
    root_stopped_flag: Arc<AtomicBool>,
    root_stopped_notify: Arc<Notify>,
}

impl Actor for PipiRootSupervisor {
    type Envelope = DynEnvelope<Self>;
    type Fault = String;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        ctx.set_strategy(Strategy::OneForOne, 16, Duration::from_secs(60));

        // Child 0: `"pipi/compute"` (started first, stopped LAST)
        let max_c = self.compute_concurrency;
        let max_p = self.compute_pending;
        let compute_outstanding = Arc::clone(&self.compute_outstanding);
        let compute_drained = Arc::clone(&self.compute_drained);
        ctx.spawn_child(
            move || {
                ComputeGateActor::new(
                    max_c,
                    max_p,
                    Arc::clone(&compute_outstanding),
                    Arc::clone(&compute_drained),
                )
            },
            SpawnOptions::new()
                .with_name("compute")
                .with_mailbox_capacity(max_p.saturating_mul(2).max(16))
                .with_max_inflight_requests(max_c.saturating_mul(8).max(128))
                .with_restart_policy(RestartPolicy::Permanent)
                .with_mailbox_restart_policy(MailboxRestartPolicy::PreserveRef),
        )
        .map_err(|err| format!("failed to spawn pipi/compute: {err}"))?;

        // Child 1: `"pipi/async_jobs"`
        let async_c = self.async_concurrency;
        let async_cap = self.async_mailbox_capacity;
        let async_refs = Arc::clone(&self.async_worker_refs);
        ctx.spawn_child(
            move || AsyncJobPoolActor::new(async_c, async_cap, Arc::clone(&async_refs)),
            SpawnOptions::new()
                .with_name("async_jobs")
                .with_restart_policy(RestartPolicy::Permanent),
        )
        .map_err(|err| format!("failed to spawn pipi/async_jobs: {err}"))?;

        // Child 2: `"pipi/app"`
        let app_pid = ctx
            .spawn_child(
                || AppSupervisorActor,
                SpawnOptions::new()
                    .with_name("app")
                    .with_restart_policy(RestartPolicy::Permanent),
            )
            .map_err(|err| format!("failed to spawn pipi/app: {err}"))?;
        *self
            .app_sup_pid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app_pid);

        Ok(())
    }

    fn on_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        // Guaranteed by Taozi to execute strictly AFTER `shutdown_all_children_reverse` completes.
        self.root_stopped_flag.store(true, Ordering::Release);
        self.root_stopped_notify.notify_waiters();
    }
}

impl Message<ExecOnRoot> for PipiRootSupervisor {
    type Reply = Result<()>;

    fn handle(&mut self, msg: ExecOnRoot, ctx: &mut Context<'_, Self, Self::Reply>) -> Self::Reply {
        (msg.0)(ctx)
    }
}

/// Central stateful supervision kernel stored inside [`AppContext::runtime`].
pub struct RuntimeKernel {
    phase: AtomicU8,
    root_pid: ActorPid<PipiRootSupervisor>,
    root_stopped_flag: Arc<AtomicBool>,
    root_stopped_notify: Arc<Notify>,
    app_sup: ActorPid<AppSupervisorActor>,
    compute: ComputeHandle,
    async_jobs: AsyncJobHandle,
    queue_sup: Mutex<Option<QueueSupervisorHandle>>,
    cron_sup: Mutex<Option<CronSupervisorHandle>>,
    programmatic_crons: Mutex<Vec<CronJobSpec>>,
    daemon_drains: Mutex<Vec<DaemonDrainHandle>>,
    daemon_slots: Mutex<Vec<Arc<DaemonStatusSlot>>>,
    shutdown_timeout: Duration,
    http_drain_timeout: Duration,
    coordinator_managed: AtomicBool,
    shutdown_completed: AtomicBool,
    shutdown_triggered: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    fatal_error: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for RuntimeKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeKernel")
            .field("phase", &self.phase())
            .field("compute", &self.compute)
            .field("async_jobs", &self.async_jobs)
            .field("shutdown_timeout", &self.shutdown_timeout)
            .field("http_drain_timeout", &self.http_drain_timeout)
            .field("has_fatal_fault", &self.has_fatal_fault())
            .finish()
    }
}

impl RuntimeKernel {
    /// Bootstraps an isolated [`ActorSystem`] and [`RuntimeKernel`] (`"pipi"` root tree +
    /// `"pipi/compute"` + `"pipi/async_jobs"` + `"pipi/app"`).
    ///
    /// # Errors
    ///
    /// Returns an error if no Tokio runtime is active or spawning core actors fails.
    pub async fn bootstrap(
        app_name: &str,
        environment: &Environment,
        cfg: &RuntimeConfig,
    ) -> Result<(ActorSystem, Arc<Self>)> {
        let rt_handle = tokio::runtime::Handle::try_current()
            .map_err(|err| Error::Message(format!("active Tokio runtime required: {err}")))?;

        let raw_node = cfg.node_name.as_deref().unwrap_or(app_name);
        let node_name = sanitize_node_name(raw_node);

        let mut builder = ActorSystem::try_builder(&node_name)?
            .runtime_handle(rt_handle)
            .pinned_shards(cfg.pinned_shards)
            .diagnostics_timing(cfg.diagnostics_timing);

        if let Some(workers) = cfg.worker_threads {
            builder = builder.worker_count(workers.max(1));
        } else if matches!(environment, Environment::Test) {
            builder = builder.worker_count(1);
        }

        #[cfg(feature = "actor-observer")]
        {
            let observer = Arc::new(taozi_observer::TracingObserver::new());
            builder = builder.observer_hook(observer as Arc<dyn taozi::ObserverHook>);
        }

        let actors = builder.build();

        let (compute_concurrency, compute_pending, max_password_bytes) =
            ComputeHandle::resolve_limits(environment, &cfg.compute);
        let (async_concurrency, async_mailbox_capacity) =
            AsyncJobHandle::resolve_limits(environment, &cfg.async_jobs);

        let compute_outstanding = Arc::new(AtomicUsize::new(0));
        let compute_drained = Arc::new(Notify::new());
        let async_worker_refs = Arc::new(Mutex::new(Vec::new()));
        let app_sup_pid = Arc::new(Mutex::new(None));
        let root_stopped_flag = Arc::new(AtomicBool::new(false));
        let root_stopped_notify = Arc::new(Notify::new());

        let root_actor = PipiRootSupervisor {
            compute_concurrency,
            compute_pending,
            compute_outstanding: Arc::clone(&compute_outstanding),
            compute_drained: Arc::clone(&compute_drained),
            async_concurrency,
            async_mailbox_capacity,
            async_worker_refs: Arc::clone(&async_worker_refs),
            app_sup_pid: Arc::clone(&app_sup_pid),
            root_stopped_flag: Arc::clone(&root_stopped_flag),
            root_stopped_notify: Arc::clone(&root_stopped_notify),
        };

        let root_pid = match actors.spawn_named("pipi", root_actor).await {
            Ok(pid) => pid,
            Err(err) => {
                let _ = actors.shutdown(Duration::from_secs(2)).await;
                return Err(err.into());
            }
        };

        let compute_ref = actors.actor_ref::<ComputeGateActor>("pipi/compute")?;
        let compute = ComputeHandle::new(
            compute_ref,
            max_password_bytes,
            compute_outstanding,
            compute_drained,
        );

        let workers = async_worker_refs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let async_jobs = AsyncJobHandle::new(workers);

        let app_sup = app_sup_pid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
                Error::Message("pipi/app supervisor failed to initialize".to_string())
            })?;

        let kernel = Arc::new(Self {
            phase: AtomicU8::new(LifecyclePhase::Ready as u8),
            root_pid,
            root_stopped_flag,
            root_stopped_notify,
            app_sup,
            compute,
            async_jobs,
            queue_sup: Mutex::new(None),
            cron_sup: Mutex::new(None),
            programmatic_crons: Mutex::new(Vec::new()),
            daemon_drains: Mutex::new(Vec::new()),
            daemon_slots: Mutex::new(Vec::new()),
            shutdown_timeout: Duration::from_millis(cfg.shutdown_timeout_ms.max(100)),
            http_drain_timeout: Duration::from_millis(cfg.http_drain_timeout_ms.max(50)),
            coordinator_managed: AtomicBool::new(false),
            shutdown_completed: AtomicBool::new(false),
            shutdown_triggered: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            fatal_error: Arc::new(Mutex::new(None)),
        });

        Ok((actors, kernel))
    }

    /// Returns the current [`LifecyclePhase`].
    #[must_use]
    pub fn phase(&self) -> LifecyclePhase {
        LifecyclePhase::from_u8(self.phase.load(Ordering::Acquire))
    }

    pub(crate) fn set_phase(&self, phase: LifecyclePhase) {
        self.phase.store(phase as u8, Ordering::Release);
    }

    /// Returns the bounded `"pipi/compute"` handle (Argon2 & blocking CPU gate).
    #[must_use]
    pub fn compute(&self) -> &ComputeHandle {
        &self.compute
    }

    /// Returns the bounded `"pipi/async_jobs"` handle (`WorkerMode::BackgroundAsync` pool).
    #[must_use]
    pub fn async_jobs(&self) -> &AsyncJobHandle {
        &self.async_jobs
    }

    /// Returns the configured HTTP in-flight drain timeout.
    #[must_use]
    pub const fn http_drain_timeout(&self) -> Duration {
        self.http_drain_timeout
    }

    /// Returns `true` if a fatal daemon or supervisor failure was recorded.
    #[must_use]
    pub fn has_fatal_fault(&self) -> bool {
        self.fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Returns the recorded fatal fault message, if any.
    #[must_use]
    pub fn fatal_fault(&self) -> Option<String> {
        self.fatal_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns `true` iff lifecycle is [`LifecyclePhase::Ready`], no fatal fault occurred,
    /// all `required: true` daemons are ready and non-degraded, and any active queue consumer is ready.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        if self.phase() != LifecyclePhase::Ready || self.has_fatal_fault() {
            return false;
        }
        {
            let slots = self
                .daemon_slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for slot in slots.iter() {
                if slot.required && (!slot.is_ready() || slot.is_degraded()) {
                    tracing::debug!(
                        daemon = %slot.name,
                        ready = slot.is_ready(),
                        degraded = slot.is_degraded(),
                        "required daemon is not ready"
                    );
                    return false;
                }
            }
        }
        {
            let queue = self
                .queue_sup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(handle) = queue.as_ref() {
                if !handle.is_ready() {
                    return false;
                }
            }
        }
        true
    }

    /// Programmatically triggers graceful shutdown (equivalent to receiving SIGINT/SIGTERM).
    pub fn request_shutdown(&self) {
        if !self.shutdown_triggered.swap(true, Ordering::AcqRel) {
            self.shutdown_notify.notify_waiters();
        }
    }

    /// Waits for either an OS shutdown signal (Ctrl+C / SIGTERM) or a programmatic/fatal trigger.
    pub async fn wait_for_shutdown_trigger(&self) {
        let manual = async {
            loop {
                let notified = self.shutdown_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.shutdown_triggered.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };

        tokio::select! {
            () = crate::boot::shutdown_signal() => {
                self.request_shutdown();
            }
            () = manual => {}
        }
    }

    pub(crate) fn set_coordinator_managed(&self, managed: bool) {
        self.coordinator_managed.store(managed, Ordering::Release);
    }

    pub(crate) fn is_coordinator_managed(&self) -> bool {
        self.coordinator_managed.load(Ordering::Acquire)
    }

    pub(crate) fn fatal_trigger(&self) -> FatalTrigger {
        FatalTrigger {
            fatal_error: Arc::clone(&self.fatal_error),
            shutdown_triggered: Arc::clone(&self.shutdown_triggered),
            shutdown_notify: Arc::clone(&self.shutdown_notify),
        }
    }

    /// Phase 1 (`Quiescing`): immediately flip `/_readiness` to `503` and freeze external
    /// ingress triggers (Cron ticks and persistent Queue pollers) while keeping `app`,
    /// `async_jobs`, and `compute` open for in-flight HTTP requests.
    pub fn begin_quiesce(&self) {
        let current = self.phase();
        if matches!(
            current,
            LifecyclePhase::Quiescing
                | LifecyclePhase::Draining
                | LifecyclePhase::TreeStopping
                | LifecyclePhase::Stopped
        ) {
            return;
        }
        self.set_phase(LifecyclePhase::Quiescing);
        if let Some(cron) = self
            .cron_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cron.freeze();
        }
        if let Some(queue) = self
            .queue_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            queue.freeze_poller();
        }
    }

    /// Attaches `"pipi/queue"` as child 3 of [`PipiRootSupervisor`].
    pub(crate) async fn start_queue_supervisor(
        &self,
        queue: Arc<Queue>,
        tags: Vec<String>,
    ) -> Result<()> {
        let running = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(true));
        let drained = Arc::new(Notify::new());
        let fatal = self.fatal_trigger();
        let sup_slot: Arc<Mutex<Option<ActorPid<QueueSupervisorActor>>>> =
            Arc::new(Mutex::new(None));

        let r_clone = Arc::clone(&running);
        let rdy_clone = Arc::clone(&ready);
        let d_clone = Arc::clone(&drained);
        let slot_clone = Arc::clone(&sup_slot);

        self.root_pid
            .call(ExecOnRoot(Box::new(move |ctx| {
                let mut actor_opt = Some(QueueSupervisorActor::new(
                    queue, tags, fatal, r_clone, rdy_clone, d_clone,
                ));
                let pid = ctx.spawn_child(
                    move || {
                        actor_opt
                            .take()
                            .expect("queue supervisor factory called once")
                    },
                    SpawnOptions::new()
                        .with_name("queue")
                        .with_restart_policy(RestartPolicy::Temporary),
                )?;
                *slot_clone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pid);
                Ok(())
            })))
            .await
            .map_err(Error::from_call_error)?;

        let sup_pid = sup_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| Error::Message("failed to capture pipi/queue handle".to_string()))?;

        *self
            .queue_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(QueueSupervisorHandle::new(sup_pid, running, ready, drained));
        Ok(())
    }

    /// Attaches `"pipi/cron"` as child 4 of [`PipiRootSupervisor`], combining any programmatic
    /// `add_cron` jobs with optional config-driven [`Scheduler`] jobs.
    pub(crate) async fn start_cron_supervisor(
        &self,
        config_scheduler: Option<&Scheduler>,
    ) -> Result<()> {
        let mut specs = self
            .programmatic_crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        if let Some(sched) = config_scheduler {
            for (job_name, job) in &sched.jobs {
                let schedule = parse_cron_schedule(&job.cron)?;
                specs.push(CronJobSpec {
                    name: job_name.clone(),
                    schedule,
                    options: CronJobOptions {
                        overlap: OverlapPolicy::SkipIfRunning,
                        timeout: None,
                        run_on_start: job.run_on_start,
                    },
                    action: CronJobAction::Subprocess(SubprocessJobSpec {
                        binary_path: sched.binary_path().to_path_buf(),
                        run: job.run.clone(),
                        shell: job.shell,
                        output: job
                            .output
                            .clone()
                            .unwrap_or_else(|| sched.default_output().clone()),
                        environment: sched.environment().clone(),
                    }),
                });
            }
        }

        if specs.is_empty() {
            return Ok(());
        }

        let total_active = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(Notify::new());
        let job_pids = Arc::new(Mutex::new(Vec::new()));

        let ta = Arc::clone(&total_active);
        let dr = Arc::clone(&drained);
        let jp = Arc::clone(&job_pids);

        self.root_pid
            .call(ExecOnRoot(Box::new(move |ctx| {
                ctx.spawn_child(
                    move || {
                        CronSupervisorActor::new(
                            specs.clone(),
                            Arc::clone(&ta),
                            Arc::clone(&dr),
                            Arc::clone(&jp),
                        )
                    },
                    SpawnOptions::new()
                        .with_name("cron")
                        .with_restart_policy(RestartPolicy::Permanent),
                )?;
                Ok(())
            })))
            .await
            .map_err(Error::from_call_error)?;

        *self
            .cron_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(CronSupervisorHandle::new(job_pids, total_active, drained));
        Ok(())
    }

    pub(crate) fn has_programmatic_crons(&self) -> bool {
        !self
            .programmatic_crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Executes Phases 2 & 3 of graceful shutdown (`Draining` -> `TreeStopping` -> `H::on_shutdown`
    /// -> `ActorSystem::shutdown`). Idempotent across repeated calls.
    pub async fn complete_shutdown<H: Hooks + ?Sized>(&self, ctx: &AppContext) -> Result<()> {
        if self.shutdown_completed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        self.begin_quiesce();
        let deadline = Instant::now() + self.shutdown_timeout;
        let remaining = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(50))
        };

        // Phase 2: Ordered subsystem drain (`cron -> queue -> daemons -> async_jobs -> compute`)
        self.set_phase(LifecyclePhase::Draining);

        let cron_handle = self
            .cron_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(cron) = cron_handle {
            cron.drain(remaining()).await;
        }

        let queue_handle = self
            .queue_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(queue) = queue_handle {
            queue.drain(remaining()).await;
        }

        let daemons = std::mem::take(
            &mut *self
                .daemon_drains
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for daemon in daemons.into_iter().rev() {
            daemon.drain(remaining()).await;
        }

        self.async_jobs.drain(remaining()).await;
        self.compute.drain(remaining()).await;

        // Phase 3: Stop `PipiRootSupervisor` first so Taozi tears down
        // `cron -> queue -> app -> async_jobs -> compute` in strict reverse order.
        self.set_phase(LifecyclePhase::TreeStopping);
        self.stop_root_tree(ctx, remaining()).await;

        H::on_shutdown(ctx).await;

        if let Err(err) = ctx.actors.shutdown(remaining()).await {
            tracing::warn!(error = %err, "taozi ActorSystem shutdown timed out");
        }
        self.set_phase(LifecyclePhase::Stopped);
        Ok(())
    }

    /// Tears down the runtime cleanly without invoking [`Hooks::on_shutdown`] (used for
    /// startup failure rollback and test cleanup).
    pub async fn shutdown_standalone(&self, ctx: &AppContext) {
        if self.shutdown_completed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.begin_quiesce();
        let deadline = Instant::now() + self.shutdown_timeout.min(Duration::from_secs(5));
        let remaining = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(50))
        };

        self.set_phase(LifecyclePhase::Draining);
        let cron_handle = self
            .cron_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(cron) = cron_handle {
            cron.drain(remaining()).await;
        }
        let queue_handle = self
            .queue_sup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(queue) = queue_handle {
            queue.drain(remaining()).await;
        }
        let daemons = std::mem::take(
            &mut *self
                .daemon_drains
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for daemon in daemons.into_iter().rev() {
            daemon.drain(remaining()).await;
        }
        self.async_jobs.drain(remaining()).await;
        self.compute.drain(remaining()).await;

        self.set_phase(LifecyclePhase::TreeStopping);
        self.stop_root_tree(ctx, remaining()).await;
        let _ = ctx.actors.shutdown(remaining()).await;
        self.set_phase(LifecyclePhase::Stopped);
    }

    async fn stop_root_tree(&self, ctx: &AppContext, timeout: Duration) {
        let _ = ctx
            .actors
            .stop_pid(self.root_pid.pid(), StopReason::Shutdown);

        let wait_root = async {
            loop {
                let notified = self.root_stopped_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.root_stopped_flag.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };

        if tokio::time::timeout(timeout, wait_root).await.is_err() {
            tracing::warn!(
                timeout_ms = timeout.as_millis(),
                "PipiRootSupervisor reverse tree shutdown timed out"
            );
        }
    }
}

/// Registration builder passed to [`Hooks::register_runtime`] to attach application actors
/// (`Shared` and `Pinned !Send`), supervised daemons, and programmatic cron jobs.
pub struct RuntimeRegistry<'a> {
    ctx: &'a AppContext,
    wait_ready_receivers: Vec<(String, oneshot::Receiver<std::result::Result<(), String>>)>,
}

impl<'a> RuntimeRegistry<'a> {
    pub(crate) fn new(ctx: &'a AppContext) -> Self {
        Self {
            ctx,
            wait_ready_receivers: Vec::new(),
        }
    }

    /// Returns default supervision options for a named application actor (`Permanent` +
    /// `PreserveRef` lossless mailbox handoff across restarts).
    #[must_use]
    pub fn service_options(name: impl Into<String>) -> SpawnOptions {
        SpawnOptions::new()
            .with_name(name)
            .with_restart_policy(RestartPolicy::Permanent)
            .with_mailbox_restart_policy(MailboxRestartPolicy::PreserveRef)
    }

    /// Spawns a Tier A (`Shared`) actor as a supervised child at `"pipi/app/<name>"` with
    /// explicit [`SpawnOptions`], returning its stable [`ActorRef<A>`].
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is an invalid segment or spawning fails.
    pub async fn spawn_actor<A, F>(
        &mut self,
        name: impl Into<String>,
        factory: F,
        opts: SpawnOptions,
    ) -> Result<ActorRef<A>>
    where
        A: Actor + Send,
        F: Factory<A>,
    {
        let name = name.into();
        let full_path = format!("pipi/app/{name}");
        let actor_ref = self.ctx.actors.actor_ref::<A>(&full_path)?;
        let opts = opts.with_name(name);

        self.ctx
            .runtime
            .app_sup
            .call(ExecOnApp(Box::new(move |ctx| {
                ctx.spawn_child(factory, opts)?;
                Ok(())
            })))
            .await
            .map_err(Error::from_call_error)?;

        Ok(actor_ref)
    }

    /// Shorthand for [`Self::spawn_actor`] with `RestartPolicy::Permanent` and
    /// `MailboxRestartPolicy::PreserveRef`.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is invalid or actor initialization fails.
    pub async fn spawn_service<A, F>(
        &mut self,
        name: impl Into<String>,
        factory: F,
    ) -> Result<ActorRef<A>>
    where
        A: Actor + Send,
        F: Factory<A>,
    {
        let name = name.into();
        let opts = Self::service_options(name.clone());
        self.spawn_actor(name, factory, opts).await
    }

    /// Spawns a Tier B (`Pinned`, `!Send` permitted) actor onto `shard` as a supervised child at
    /// `"pipi/app/<name>"`, returning its `Send + Sync` [`ActorRef<A>`].
    ///
    /// # Errors
    ///
    /// Returns an error if `shard` does not exist, `name` is invalid, or spawning fails.
    pub async fn spawn_pinned_actor<A, F>(
        &mut self,
        shard: ShardId,
        name: impl Into<String>,
        factory: F,
        opts: SpawnOptions,
    ) -> Result<ActorRef<A>>
    where
        A: Actor,
        F: Factory<A>,
    {
        let name = name.into();
        let full_path = format!("pipi/app/{name}");
        let actor_ref = self.ctx.actors.actor_ref::<A>(&full_path)?;
        let opts = opts.with_name(name);
        let pid_slot: Arc<Mutex<Option<ActorPid<A>>>> = Arc::new(Mutex::new(None));
        let pid_slot_clone = Arc::clone(&pid_slot);

        self.ctx
            .runtime
            .app_sup
            .call(ExecOnApp(Box::new(move |ctx| {
                let pid = ctx.spawn_child_pinned(shard, factory, opts)?;
                *pid_slot_clone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pid);
                Ok(())
            })))
            .await
            .map_err(Error::from_call_error)?;

        let child_pid = pid_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
                Error::Message(format!("failed to capture pinned actor `{full_path}`"))
            })?;

        // Wait until the target pinned OS thread finishes `A::on_start` and binds `full_path`
        // in the `Ref` directory so the very first `ActorHandle<A>` HTTP request never hits 503.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while actor_ref.resolve().is_none() {
            if !child_pid.is_alive() {
                return Err(Error::Message(format!(
                    "pinned actor `{full_path}` terminated during startup"
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout(format!(
                    "timed out waiting for pinned actor `{full_path}` to publish its Ref path"
                )));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        Ok(actor_ref)
    }

    /// Spawns a Tier B (`Pinned`, `!Send` permitted) actor onto a shard selected deterministically
    /// by hashing `key` modulo `actors.pinned_shard_count()`.
    ///
    /// # Errors
    ///
    /// Returns an error if `pinned_shards == 0`, `name` is invalid, or spawning fails.
    pub async fn spawn_sharded_actor<A, F, K: Hash>(
        &mut self,
        key: &K,
        name: impl Into<String>,
        factory: F,
        opts: SpawnOptions,
    ) -> Result<ActorRef<A>>
    where
        A: Actor,
        F: Factory<A>,
    {
        let count = self.ctx.actors.pinned_shard_count();
        if count == 0 {
            return Err(Error::Message(
                "spawn_sharded_actor requires runtime.pinned_shards > 0".to_string(),
            ));
        }
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let shard_idx = u16::try_from(hasher.finish() % (count as u64)).unwrap_or(0);
        self.spawn_pinned_actor(ShardId(shard_idx), name, factory, opts)
            .await
    }

    /// Registers a supervised long-running background daemon under `"pipi/app"` (aligned with
    /// Go `pi.AddWorker` semantics).
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is invalid or spawning the runner actor fails.
    pub async fn add_daemon<F, Fut>(
        &mut self,
        name: impl Into<String>,
        policy: DaemonPolicy,
        factory: F,
    ) -> Result<()>
    where
        F: Fn(DaemonContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let name = name.into();
        let seg = format!("daemon_{name}");
        // Validate logical path eagerly.
        let _ = taozi::parse_ref(&format!("pipi/app/{seg}"))?;

        let status_slot = Arc::new(DaemonStatusSlot::new(
            name.clone(),
            policy.required,
            !policy.wait_ready,
        ));
        self.ctx
            .runtime
            .daemon_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::clone(&status_slot));

        let (wait_tx, wait_rx) = if policy.wait_ready {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let running = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(Notify::new());
        let shutdown_timeout = policy.shutdown_timeout;
        let app_ctx = self.ctx.clone();
        let fatal = self.ctx.runtime.fatal_trigger();
        let daemon_factory: daemon::DaemonFactory = Arc::new(move |dctx| Box::pin(factory(dctx)));
        let pid_slot: Arc<Mutex<Option<ActorPid<DaemonRunnerActor>>>> = Arc::new(Mutex::new(None));

        let name_for_actor = name.clone();
        let r_clone = Arc::clone(&running);
        let d_clone = Arc::clone(&drained);
        let slot_clone = Arc::clone(&pid_slot);

        self.ctx
            .runtime
            .app_sup
            .call(ExecOnApp(Box::new(move |ctx| {
                let mut runner_opt = Some(DaemonRunnerActor::new(
                    name_for_actor,
                    policy,
                    daemon_factory,
                    app_ctx,
                    fatal,
                    status_slot,
                    r_clone,
                    d_clone,
                    wait_tx,
                ));
                let pid = ctx.spawn_child(
                    move || {
                        runner_opt
                            .take()
                            .expect("daemon runner factory called once")
                    },
                    SpawnOptions::new()
                        .with_name(seg)
                        .with_restart_policy(RestartPolicy::Temporary),
                )?;
                *slot_clone
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pid);
                Ok(())
            })))
            .await
            .map_err(Error::from_call_error)?;

        let runner = pid_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| Error::Message(format!("failed to capture daemon `{name}` handle")))?;

        self.ctx
            .runtime
            .daemon_drains
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(DaemonDrainHandle {
                name: name.clone(),
                runner,
                running,
                drained,
                shutdown_timeout,
            });

        if let Some(rx) = wait_rx {
            self.wait_ready_receivers.push((name, rx));
        }
        Ok(())
    }

    /// Registers a programmatic overlap-safe Rust Cron job executed inside `"pipi/cron"`.
    ///
    /// Supports 5-field (`"*/5 * * * *"`), 6-field (`"*/5 * * * * *"`), 7-field Quartz, and
    /// English expressions (`"run every 1 second"`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Scheduler`] if `schedule_expr` cannot be parsed.
    pub fn add_cron<F, Fut>(
        &mut self,
        name: impl Into<String>,
        schedule_expr: &str,
        options: CronJobOptions,
        handler: F,
    ) -> Result<()>
    where
        F: Fn(CronContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let schedule = parse_cron_schedule(schedule_expr)?;
        let spec = CronJobSpec {
            name: name.into(),
            schedule,
            options,
            action: CronJobAction::Closure {
                handler: Arc::new(move |cctx| Box::pin(handler(cctx))),
                app_context: Arc::new(self.ctx.clone()),
            },
        };
        self.ctx
            .runtime
            .programmatic_crons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(spec);
        Ok(())
    }

    /// Awaits all daemons registered with `wait_ready: true` to call [`DaemonContext::mark_ready`].
    pub(crate) async fn wait_all_ready(self) -> Result<()> {
        for (name, rx) in self.wait_ready_receivers {
            match rx.await {
                Ok(Ok(())) => {}
                Ok(Err(reason)) => return Err(Error::Worker(reason)),
                Err(_) => {
                    return Err(Error::Worker(format!(
                        "daemon `{name}` dropped readiness channel before marking ready"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn sanitize_node_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '\\' | '?' | '#' | '%') {
                '-'
            } else {
                ch
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "pipi".to_string()
    } else {
        cleaned
    }
}
