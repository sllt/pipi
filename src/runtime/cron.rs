#![forbid(unsafe_code)]

//! Actor-based overlap-safe Cron scheduler (`"pipi/cron"`).
//!
//! Replaces `tokio-cron-scheduler` and blocking `duct_sh` calls with per-job supervised
//! [`CronJobActor`]s scheduled on Taozi's sharded `DelayQueue` timer wheel, supporting
//! [`OverlapPolicy`], per-run timeouts, asynchronous `tokio::process::Command` with
//! `kill_on_drop(true)`, and clean Phase 1 freeze + Phase 2 drain.

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use regex::Regex;
use taozi::prelude::*;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    app::AppContext,
    environment::Environment,
    scheduler::{self, Output},
    Result,
};

static RE_IS_CRON_SYNTAX: OnceLock<Regex> = OnceLock::new();

fn is_cron_syntax(expr: &str) -> bool {
    let re = RE_IS_CRON_SYNTAX.get_or_init(|| Regex::new(r"^[\*\d]").expect("valid cron regex"));
    re.is_match(expr.trim())
}

/// Overlap handling policy when a cron tick arrives while a previous execution is still running.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlapPolicy {
    /// Skip the incoming tick while an execution is already active (default).
    #[default]
    SkipIfRunning,
    /// Coalesce incoming ticks while active into at most one queued follow-up execution
    /// (dropped if shutdown starts before it begins).
    QueueNext,
    /// Permit up to `max_concurrency` overlapping executions (clamped to `>= 1`).
    AllowConcurrent(usize),
}

/// Options for programmatic or config-driven cron jobs.
#[derive(Clone, Debug, Default)]
pub struct CronJobOptions {
    /// Behavior when a new tick fires while a previous run is still active.
    pub overlap: OverlapPolicy,
    /// Optional per-run execution timeout (timed-out child processes are terminated via `kill_on_drop`).
    pub timeout: Option<Duration>,
    /// When `true`, triggers one immediate run as soon as the scheduler starts.
    pub run_on_start: bool,
}

impl CronJobOptions {
    /// Creates default cron options (`SkipIfRunning`, no timeout, `run_on_start = false`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the overlap handling policy.
    #[must_use]
    pub const fn overlap(mut self, overlap: OverlapPolicy) -> Self {
        self.overlap = overlap;
        self
    }

    /// Sets an optional per-execution timeout.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Configures whether to run immediately once on scheduler start.
    #[must_use]
    pub const fn run_on_start(mut self, run_on_start: bool) -> Self {
        self.run_on_start = run_on_start;
        self
    }
}

/// Context passed into programmatic Rust cron handlers registered via `RuntimeRegistry::add_cron`.
#[derive(Clone)]
pub struct CronContext {
    pub(crate) job_name: String,
    pub(crate) app_context: AppContext,
    pub(crate) cancel: CancellationToken,
}

impl CronContext {
    /// Returns the registered cron job name.
    #[must_use]
    pub fn job_name(&self) -> &str {
        &self.job_name
    }

    /// Returns a reference to the application [`AppContext`].
    #[must_use]
    pub const fn app_context(&self) -> &AppContext {
        &self.app_context
    }

    /// Returns a cancellation token fired on job timeout or graceful shutdown.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
}

pub(crate) type BoxedCronFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'static>>;
pub(crate) type CronHandler = Arc<dyn Fn(CronContext) -> BoxedCronFuture + Send + Sync>;

#[derive(Clone)]
pub(crate) struct SubprocessJobSpec {
    pub(crate) binary_path: PathBuf,
    pub(crate) run: String,
    pub(crate) shell: bool,
    pub(crate) output: Output,
    pub(crate) environment: Environment,
}

#[derive(Clone)]
pub(crate) enum CronJobAction {
    Closure {
        handler: CronHandler,
        app_context: Arc<AppContext>,
    },
    Subprocess(SubprocessJobSpec),
}

#[derive(Clone)]
pub(crate) struct CronJobSpec {
    pub(crate) name: String,
    pub(crate) schedule: cron::Schedule,
    pub(crate) options: CronJobOptions,
    pub(crate) action: CronJobAction,
}

/// Parses a 5-, 6-, or 7-field cron expression or English phrase into a [`cron::Schedule`].
///
/// # Errors
///
/// Returns [`scheduler::Error::InvalidCronSyntax`] if parsing fails.
pub(crate) fn parse_cron_schedule(
    expr: &str,
) -> std::result::Result<cron::Schedule, scheduler::Error> {
    let trimmed = expr.trim();
    let cron_syntax = if is_cron_syntax(trimmed) {
        let fields: Vec<&str> = trimmed.split_whitespace().collect();
        if fields.len() == 5 {
            format!("0 {trimmed}")
        } else {
            trimmed.to_string()
        }
    } else {
        english_to_cron::str_cron_syntax(trimmed).map_err(|err| {
            scheduler::Error::InvalidCronSyntax {
                cron: expr.to_string(),
                error: err.to_string(),
            }
        })?
    };

    cron::Schedule::from_str(&cron_syntax).map_err(|err| scheduler::Error::InvalidCronSyntax {
        cron: expr.to_string(),
        error: err.to_string(),
    })
}

/// Sanitizes an arbitrary YAML cron job name into a valid Taozi child path segment.
pub(crate) fn sanitize_segment_name(idx: usize, raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("job_{idx}")
    } else {
        format!("job_{idx}_{trimmed}")
    }
}

struct CronTick;
struct RunOnStart;
struct RunCompleted;
struct FreezeCronJob;

/// Individual supervised actor driving one scheduled cron job.
pub(crate) struct CronJobActor {
    spec: CronJobSpec,
    running: usize,
    queued_followup: bool,
    skipped_count: Arc<AtomicU64>,
    frozen: bool,
    next_timer: Option<TimerRef>,
    job_cancel: CancellationToken,
    total_active: Arc<AtomicUsize>,
    drained: Arc<Notify>,
}

impl CronJobActor {
    fn new(spec: CronJobSpec, total_active: Arc<AtomicUsize>, drained: Arc<Notify>) -> Self {
        Self {
            spec,
            running: 0,
            queued_followup: false,
            skipped_count: Arc::new(AtomicU64::new(0)),
            frozen: false,
            next_timer: None,
            job_cancel: CancellationToken::new(),
            total_active,
            drained,
        }
    }

    fn schedule_next_tick(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        if self.frozen {
            return;
        }
        let now = chrono::Utc::now();
        let Some(next) = self.spec.schedule.upcoming(chrono::Utc).next() else {
            tracing::warn!(job = %self.spec.name, "cron schedule has no upcoming trigger");
            return;
        };
        let delay = (next - now)
            .to_std()
            .unwrap_or(Duration::from_millis(1))
            .max(Duration::from_millis(1));
        if let Ok(timer) = ctx.send_after(delay, CronTick) {
            self.next_timer = Some(timer);
        }
    }

    fn try_trigger_run(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        if self.frozen {
            return;
        }
        match self.spec.options.overlap {
            OverlapPolicy::SkipIfRunning if self.running >= 1 => {
                self.skipped_count.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    job = %self.spec.name,
                    "skipping overlapping cron tick (OverlapPolicy::SkipIfRunning)"
                );
                return;
            }
            OverlapPolicy::QueueNext if self.running >= 1 => {
                self.queued_followup = true;
                tracing::debug!(
                    job = %self.spec.name,
                    "coalescing overlapping cron tick into single queued run (OverlapPolicy::QueueNext)"
                );
                return;
            }
            OverlapPolicy::AllowConcurrent(max) if self.running >= max.max(1) => {
                self.skipped_count.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    job = %self.spec.name,
                    max_concurrency = max.max(1),
                    "skipping cron tick at max concurrency"
                );
                return;
            }
            _ => {}
        }
        self.spawn_execution(ctx);
    }

    fn spawn_execution(&mut self, ctx: &mut ActorCtx<'_, Self>) {
        self.running += 1;
        self.total_active.fetch_add(1, Ordering::AcqRel);

        let self_pid = ctx.self_pid();
        let action = self.spec.action.clone();
        let job_name = self.spec.name.clone();
        let timeout = self.spec.options.timeout;
        let run_cancel = self.job_cancel.child_token();
        let total_active = Arc::clone(&self.total_active);
        let drained = Arc::clone(&self.drained);

        tokio::spawn(async move {
            struct ActiveGuard {
                total_active: Arc<AtomicUsize>,
                drained: Arc<Notify>,
            }
            impl Drop for ActiveGuard {
                fn drop(&mut self) {
                    if self.total_active.fetch_sub(1, Ordering::AcqRel) == 1 {
                        self.drained.notify_waiters();
                    }
                }
            }
            let _active_guard = ActiveGuard {
                total_active,
                drained,
            };

            let start = Instant::now();
            let exec_fut = execute_cron_action(&job_name, action, run_cancel.clone());
            let guarded = AssertUnwindSafe(exec_fut).catch_unwind();

            let result = if let Some(limit) = timeout {
                match tokio::time::timeout(limit, guarded).await {
                    Ok(res) => Some(res),
                    Err(_) => {
                        run_cancel.cancel();
                        tracing::error!(
                            job = %job_name,
                            timeout_ms = limit.as_millis(),
                            "cron job timed out"
                        );
                        None
                    }
                }
            } else {
                Some(guarded.await)
            };

            match result {
                Some(Ok(Ok(()))) => {
                    tracing::debug!(
                        job = %job_name,
                        duration = ?start.elapsed(),
                        "cron job finished"
                    );
                }
                Some(Ok(Err(err))) => {
                    tracing::error!(
                        job = %job_name,
                        duration = ?start.elapsed(),
                        error = %err,
                        "cron job execution failed"
                    );
                }
                Some(Err(_panic)) => {
                    tracing::error!(
                        job = %job_name,
                        duration = ?start.elapsed(),
                        "cron job panicked (isolated by CronJobActor)"
                    );
                }
                None => {}
            }

            let _ = self_pid.send(RunCompleted);
        });
    }
}

impl Actor for CronJobActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = taozi::Infallible;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        if self.spec.options.run_on_start {
            let _ = ctx.self_pid().send(RunOnStart);
        }
        self.schedule_next_tick(ctx);
        Ok(())
    }

    fn on_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        self.frozen = true;
        self.queued_followup = false;
        if let Some(timer) = self.next_timer.take() {
            timer.cancel();
        }
        self.job_cancel.cancel();
    }
}

impl Message<RunOnStart> for CronJobActor {
    type Reply = ();

    fn handle(&mut self, _msg: RunOnStart, ctx: &mut Context<'_, Self, Self::Reply>) {
        self.try_trigger_run(ctx);
    }
}

impl Message<CronTick> for CronJobActor {
    type Reply = ();

    fn handle(&mut self, _msg: CronTick, ctx: &mut Context<'_, Self, Self::Reply>) {
        if self.frozen {
            return;
        }
        self.try_trigger_run(ctx);
        self.schedule_next_tick(ctx);
    }
}

impl Message<RunCompleted> for CronJobActor {
    type Reply = ();

    fn handle(&mut self, _msg: RunCompleted, ctx: &mut Context<'_, Self, Self::Reply>) {
        self.running = self.running.saturating_sub(1);
        if self.queued_followup && !self.frozen && self.running == 0 {
            self.queued_followup = false;
            self.spawn_execution(ctx);
        }
    }
}

impl Message<FreezeCronJob> for CronJobActor {
    type Reply = ();

    fn handle(&mut self, _msg: FreezeCronJob, _ctx: &mut Context<'_, Self, Self::Reply>) {
        self.frozen = true;
        self.queued_followup = false;
        if let Some(timer) = self.next_timer.take() {
            timer.cancel();
        }
        self.job_cancel.cancel();
    }
}

async fn execute_cron_action(
    job_name: &str,
    action: CronJobAction,
    cancel: CancellationToken,
) -> Result<()> {
    match action {
        CronJobAction::Closure {
            handler,
            app_context,
        } => {
            let ctx = CronContext {
                job_name: job_name.to_string(),
                app_context: (*app_context).clone(),
                cancel,
            };
            handler(ctx).await
        }
        CronJobAction::Subprocess(spec) => execute_subprocess_async(&spec, cancel).await,
    }
}

pub(crate) async fn execute_subprocess_async(
    spec: &SubprocessJobSpec,
    cancel: CancellationToken,
) -> Result<()> {
    let mut cmd = if spec.shell {
        #[cfg(unix)]
        {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(&spec.run);
            c
        }
        #[cfg(windows)]
        {
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(&spec.run);
            c
        }
    } else {
        // Structured direct invocation with no shell — safe even when binary_path contains spaces.
        let mut c = tokio::process::Command::new(&spec.binary_path);
        c.arg("task");
        for arg in spec.run.split_whitespace() {
            c.arg(arg);
        }
        c
    };

    cmd.env("PIPI_ENV", spec.environment.to_string())
        .kill_on_drop(true);

    match spec.output {
        Output::Silent => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        Output::STDOUT => {
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }
    }

    let mut child = cmd.spawn()?;
    tokio::select! {
        status = child.wait() => {
            let status = status?;
            if !status.success() {
                tracing::warn!(
                    status_code = ?status.code(),
                    run = %spec.run,
                    "scheduled subprocess exited with non-zero status"
                );
            }
            Ok(())
        }
        () = cancel.cancelled() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Ok(())
        }
    }
}

/// Supervisor actor under `"pipi/cron"` owning one [`CronJobActor`] per registered job.
pub(crate) struct CronSupervisorActor {
    specs: Vec<CronJobSpec>,
    total_active: Arc<AtomicUsize>,
    drained: Arc<Notify>,
    job_pids: Arc<std::sync::Mutex<Vec<ActorPid<CronJobActor>>>>,
}

impl CronSupervisorActor {
    pub(crate) fn new(
        specs: Vec<CronJobSpec>,
        total_active: Arc<AtomicUsize>,
        drained: Arc<Notify>,
        job_pids: Arc<std::sync::Mutex<Vec<ActorPid<CronJobActor>>>>,
    ) -> Self {
        Self {
            specs,
            total_active,
            drained,
            job_pids,
        }
    }
}

impl Actor for CronSupervisorActor {
    type Envelope = DynEnvelope<Self>;
    type Fault = String;

    fn on_start(&mut self, ctx: &mut ActorCtx<'_, Self>) -> std::result::Result<(), Self::Fault> {
        ctx.set_strategy(Strategy::OneForOne, 16, Duration::from_secs(60));
        let mut pids = Vec::with_capacity(self.specs.len());
        for (idx, spec) in self.specs.iter().enumerate() {
            let seg = sanitize_segment_name(idx, &spec.name);
            let spec_clone = spec.clone();
            let total_active = Arc::clone(&self.total_active);
            let drained = Arc::clone(&self.drained);
            let pid = ctx
                .spawn_child(
                    move || {
                        CronJobActor::new(
                            spec_clone.clone(),
                            Arc::clone(&total_active),
                            Arc::clone(&drained),
                        )
                    },
                    SpawnOptions::new()
                        .with_name(seg.clone())
                        .with_restart_policy(RestartPolicy::Permanent),
                )
                .map_err(|err| {
                    format!("failed to spawn cron job `{}` ({seg}): {err}", spec.name)
                })?;
            pids.push(pid);
        }

        let mut guard = self
            .job_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = pids;
        Ok(())
    }
}

/// Handle to freeze ticks in Phase 1 (`Quiescing`) and drain running cron executions in Phase 2.
pub(crate) struct CronSupervisorHandle {
    job_pids: Arc<std::sync::Mutex<Vec<ActorPid<CronJobActor>>>>,
    total_active: Arc<AtomicUsize>,
    drained: Arc<Notify>,
    frozen: AtomicBool,
}

impl CronSupervisorHandle {
    pub(crate) fn new(
        job_pids: Arc<std::sync::Mutex<Vec<ActorPid<CronJobActor>>>>,
        total_active: Arc<AtomicUsize>,
        drained: Arc<Notify>,
    ) -> Self {
        Self {
            job_pids,
            total_active,
            drained,
            frozen: AtomicBool::new(false),
        }
    }

    /// Phase 1 (`Quiescing`): stop all scheduled timers and cancel running job tokens.
    pub(crate) fn freeze(&self) {
        if self.frozen.swap(true, Ordering::AcqRel) {
            return;
        }
        let pids = self
            .job_pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for pid in pids {
            let _ = pid.send(FreezeCronJob);
        }
    }

    /// Phase 2 (`Draining`): await completion/cancellation of all active cron runs within `timeout`.
    pub(crate) async fn drain(&self, timeout: Duration) {
        self.freeze();
        let wait_zero = async {
            loop {
                let notified = self.drained.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.total_active.load(Ordering::Acquire) == 0 {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(timeout, wait_zero).await.is_err() {
            tracing::warn!(
                remaining = self.total_active.load(Ordering::Acquire),
                "cron scheduler drain timed out"
            );
        }
    }
}
