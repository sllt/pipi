//! End-to-end integration tests for the Pipi × Taozi stateful supervision microkernel.

use std::{
    backtrace::Backtrace,
    cell::RefCell,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::{get, post},
    Router,
};
use pipi::{
    app::{AppContext, Hooks},
    bgworker::{BackgroundWorker, Queue},
    boot::{self, BootResult, ServeParams, StartMode},
    config::{Config, WorkerMode},
    controller::{format, monitoring, AppRoutes, Routes},
    environment::Environment,
    hash,
    prelude::*,
    runtime::{
        ActorHandle, CronJobOptions, DaemonPolicy, LifecyclePhase, NamedActor, OverlapPolicy,
        RuntimeRegistry, SupervisionMode,
    },
    taozi,
    task::Tasks,
    tests_cfg, Error, Result,
};
use rstest::rstest;
use serde_json::{json, Value};
use taozi::prelude::*;
use tokio::sync::{Barrier, Notify};
use tower::ServiceExt;

#[cfg(feature = "with-db")]
use std::path::Path;

// ============================================================================
// Test 1: Dual-mode (Tier A Shared + Tier B Pinned !Send) ActorHandle & PreserveRef
// ============================================================================

#[derive(Actor, Default)]
struct SharedCounter {
    count: u64,
}

#[messages]
impl SharedCounter {
    fn inc(&mut self, by: u64) -> u64 {
        self.count += by;
        self.count
    }
}

impl NamedActor for SharedCounter {
    const PATH: &'static str = "pipi/app/shared_counter";
}

#[derive(Actor)]
struct PinnedBook {
    incarnation: u64,
    bids: Rc<RefCell<Vec<u64>>>,
}

#[messages]
impl PinnedBook {
    fn place_bid(&mut self, price: u64) -> std::result::Result<(u64, usize), Error> {
        if price == 0 {
            return Err(Error::BadRequest("price must be positive".to_string()));
        }
        let mut bids = self.bids.borrow_mut();
        bids.push(price);
        Ok((self.incarnation, bids.len()))
    }

    fn boom(&mut self) -> u64 {
        panic!("simulated pinned actor panic");
    }
}

impl NamedActor for PinnedBook {
    const PATH: &'static str = "pipi/app/pinned_book";
}

struct DualModeApp;

#[async_trait]
impl Hooks for DualModeApp {
    fn app_name() -> &'static str {
        "dual_mode_app"
    }

    async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
        let ctx = boot::create_context::<Self>(env, config).await?;
        boot::run_app::<Self>(&mode, ctx).await
    }

    async fn register_runtime(reg: &mut RuntimeRegistry<'_>, _ctx: &AppContext) -> Result<()> {
        reg.spawn_service("shared_counter", SharedCounter::default)
            .await?;
        let inc = Arc::new(AtomicUsize::new(0));
        reg.spawn_pinned_actor(
            ShardId(0),
            "pinned_book",
            move || {
                let generation = inc.fetch_add(1, Ordering::AcqRel) as u64 + 1;
                PinnedBook {
                    incarnation: generation,
                    bids: Rc::new(RefCell::new(Vec::new())),
                }
            },
            RuntimeRegistry::service_options("pinned_book"),
        )
        .await?;
        Ok(())
    }

    fn routes(_ctx: &AppContext) -> AppRoutes {
        async fn inc_counter(ActorHandle(counter): ActorHandle<SharedCounter>) -> Result<Response> {
            let value = counter
                .call(Inc { by: 3 })
                .await
                .map_err(Error::from_call_error)?;
            format::json(json!({ "count": value }))
        }

        async fn bid(
            ActorHandle(book): ActorHandle<PinnedBook>,
            axum::extract::Path(price): axum::extract::Path<u64>,
        ) -> Result<Response> {
            let (incarnation, depth) = book
                .call(PlaceBid { price })
                .await
                .map_err(Error::from_call_error)?;
            format::json(json!({ "incarnation": incarnation, "depth": depth }))
        }

        async fn crash_book(ActorHandle(book): ActorHandle<PinnedBook>) -> Result<Response> {
            let _ = book.call(Boom).await.map_err(Error::from_call_error)?;
            format::json(json!({ "ok": true }))
        }

        AppRoutes::empty().add_route(
            Routes::new()
                .add("/counter", post(inc_counter))
                .add("/bid/{price}", post(bid))
                .add("/crash", post(crash_book)),
        )
    }

    async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
        Ok(())
    }

    fn register_tasks(_tasks: &mut Tasks) {}

    #[cfg(feature = "with-db")]
    async fn truncate(_ctx: &AppContext) -> Result<()> {
        Ok(())
    }

    #[cfg(feature = "with-db")]
    async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_mode_actor_handle_and_preserve_ref_self_healing() {
    let mut cfg = tests_cfg::config::test_config();
    cfg.runtime.pinned_shards = 1;
    let boot = DualModeApp::boot(StartMode::ServerOnly, &Environment::Test, cfg)
        .await
        .expect("boot dual mode app");
    let router = boot.router.clone().expect("router built");

    // 1. Call Tier A Shared actor via ActorHandle<SharedCounter>
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/counter")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body["count"], 3);

    // 2. Call Tier B Pinned !Send actor via ActorHandle<PinnedBook>
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/bid/65000")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body["incarnation"], 1);
    assert_eq!(body["depth"], 1);

    // 3. Domain rejection returns 400 and does NOT restart PinnedBook (still incarnation 1)
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/bid/0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // 4. Panic crashes incarnation 1 (HTTP 503), then PreserveRef + OneForOne heals to incarnation 2
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/crash")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Retry briefly until the supervisor finishes swapping incarnation 2 into place
    let mut healed = None;
    for _ in 0..40 {
        let res = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/bid/68000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if res.status() == StatusCode::OK {
            let body: Value =
                serde_json::from_slice(&to_bytes(res.into_body(), 1024).await.unwrap()).unwrap();
            healed = Some(body);
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let healed = healed.expect("PinnedBook should self-heal to incarnation 2");
    assert_eq!(healed["incarnation"], 2);
    assert_eq!(healed["depth"], 1);

    boot.app_context
        .runtime
        .shutdown_standalone(&boot.app_context)
        .await;
}

// ============================================================================
// Test 2: Error Mapping & WithBacktrace Preservation
// ============================================================================

fn wrap_backtraces(mut err: Error, depth: u8) -> Error {
    for _ in 0..depth {
        err = Error::WithBacktrace {
            inner: Box::new(err),
            backtrace: Box::new(Backtrace::disabled()),
        };
    }
    err
}

fn actor_err_for_case(kind: &'static str) -> Error {
    match kind {
        "rejected" => Error::from_call_error::<(), Error>(CallError::Rejected(Error::BadRequest(
            "bad domain input".to_string(),
        ))),
        "mailbox_full" => Error::from_call_error::<(), taozi::Infallible>(CallError::Send(
            SendError::MailboxFull(()),
        )),
        "timeout" => Error::from_call_error::<(), taozi::Infallible>(CallError::Timeout),
        "closed" => {
            Error::from_call_error::<(), taozi::Infallible>(CallError::Send(SendError::Closed(())))
        }
        "shutdown" => Error::from_call_error::<(), taozi::Infallible>(CallError::Send(
            SendError::SystemShutdown(()),
        )),
        _ => panic!("unknown case"),
    }
}

#[rstest]
#[case::rejected("rejected", StatusCode::BAD_REQUEST)]
#[case::mailbox_full("mailbox_full", StatusCode::TOO_MANY_REQUESTS)]
#[case::timeout("timeout", StatusCode::GATEWAY_TIMEOUT)]
#[case::closed("closed", StatusCode::SERVICE_UNAVAILABLE)]
#[case::shutdown("shutdown", StatusCode::SERVICE_UNAVAILABLE)]
#[tokio::test]
async fn actor_error_mapping_and_backtrace_preservation(
    #[case] kind: &'static str,
    #[case] expected_status: StatusCode,
    #[values(0, 1, 2)] depth: u8,
) {
    let app = Router::new().route(
        "/",
        get(move || async move { wrap_backtraces(actor_err_for_case(kind), depth) }),
    );
    let res = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), expected_status);
}

// ============================================================================
// Test 3: Daemons (Fatal / Restart / Degrade), wait_ready Rollback, & Readiness
// ============================================================================

#[derive(Actor)]
#[actor(on_stop = Self::record_stop)]
struct StopRecorderActor {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl StopRecorderActor {
    fn record_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        self.log.lock().unwrap().push(self.label.to_string());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_wait_ready_failure_rolls_back_started_siblings() {
    let stop_log = Arc::new(Mutex::new(Vec::<String>::new()));

    struct FailingReadyApp;

    #[async_trait]
    impl Hooks for FailingReadyApp {
        fn app_name() -> &'static str {
            "failing_ready_app"
        }
        async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
            let ctx = boot::create_context::<Self>(env, config).await?;
            boot::run_app::<Self>(&mode, ctx).await
        }
        async fn register_runtime(reg: &mut RuntimeRegistry<'_>, ctx: &AppContext) -> Result<()> {
            let log = ctx
                .shared_store
                .get::<Arc<Mutex<Vec<String>>>>()
                .expect("log in store");
            reg.spawn_service("sibling", move || StopRecorderActor {
                label: "sibling_stopped",
                log: Arc::clone(&log),
            })
            .await?;

            // Exits cleanly WITHOUT calling mark_ready() while wait_ready == true!
            reg.add_daemon(
                "premature_exit",
                DaemonPolicy::new().wait_ready(true),
                |_dctx| async move { Ok(()) },
            )
            .await?;
            Ok(())
        }
        fn routes(_ctx: &AppContext) -> AppRoutes {
            AppRoutes::empty()
        }
        async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
            Ok(())
        }
        fn register_tasks(_tasks: &mut Tasks) {}
        #[cfg(feature = "with-db")]
        async fn truncate(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }
        #[cfg(feature = "with-db")]
        async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
            Ok(())
        }
    }

    let cfg = tests_cfg::config::test_config();
    let ctx = boot::create_context::<FailingReadyApp>(&Environment::Test, cfg)
        .await
        .unwrap();
    ctx.shared_store.insert(Arc::clone(&stop_log));

    let err = boot::run_app::<FailingReadyApp>(&StartMode::ServerOnly, ctx)
        .await
        .err()
        .expect("startup must fail when wait_ready daemon exits before mark_ready");
    assert!(
        err.to_string().contains("mark_ready"),
        "unexpected error: {err}"
    );
    assert_eq!(
        *stop_log.lock().unwrap(),
        vec!["sibling_stopped".to_string()],
        "already-started sibling actor must be stopped during rollback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_readiness_and_degrade_semantics() {
    let fail_gen1 = Arc::new(Notify::new());
    let release_gen2_ready = Arc::new(Notify::new());
    let gen2_entered = Arc::new(Notify::new());
    let degrade_attempts = Arc::new(AtomicUsize::new(0));

    struct SupervisedDaemonsApp;

    #[async_trait]
    impl Hooks for SupervisedDaemonsApp {
        fn app_name() -> &'static str {
            "supervised_daemons_app"
        }
        async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
            let ctx = boot::create_context::<Self>(env, config).await?;
            boot::run_app::<Self>(&mode, ctx).await
        }
        async fn register_runtime(reg: &mut RuntimeRegistry<'_>, ctx: &AppContext) -> Result<()> {
            let fail1 = ctx.shared_store.get::<Arc<Notify>>().unwrap();
            let (gen2_enter, gen2_rel, deg_cnt) = ctx
                .shared_store
                .get::<(Arc<Notify>, Arc<Notify>, Arc<AtomicUsize>)>()
                .unwrap();

            reg.add_daemon(
                "required_worker",
                DaemonPolicy::new()
                    .mode(SupervisionMode::Restart)
                    .required(true)
                    .wait_ready(true)
                    .backoff_initial(Duration::from_millis(20))
                    .backoff_max(Duration::from_millis(40))
                    .max_restarts(3),
                move |dctx| {
                    let fail1 = Arc::clone(&fail1);
                    let gen2_enter = Arc::clone(&gen2_enter);
                    let gen2_rel = Arc::clone(&gen2_rel);
                    async move {
                        if dctx.generation() == 1 {
                            dctx.mark_ready();
                            tokio::select! {
                                () = fail1.notified() => Err(Error::Worker("boom gen 1".into())),
                                () = dctx.cancelled() => Ok(()),
                            }
                        } else {
                            gen2_enter.notify_waiters();
                            tokio::select! {
                                () = gen2_rel.notified() => {}
                                () = dctx.cancelled() => return Ok(()),
                            }
                            dctx.mark_ready();
                            dctx.cancelled().await;
                            Ok(())
                        }
                    }
                },
            )
            .await?;

            reg.add_daemon(
                "optional_sidecar",
                DaemonPolicy::new()
                    .mode(SupervisionMode::Degrade)
                    .required(false)
                    .backoff_initial(Duration::from_millis(10))
                    .backoff_max(Duration::from_millis(20))
                    .max_restarts(1),
                move |_dctx| {
                    let deg_cnt = Arc::clone(&deg_cnt);
                    async move {
                        deg_cnt.fetch_add(1, Ordering::AcqRel);
                        Err(Error::Worker("sidecar crash".into()))
                    }
                },
            )
            .await?;

            Ok(())
        }
        fn routes(_ctx: &AppContext) -> AppRoutes {
            AppRoutes::empty().add_route(monitoring::routes())
        }
        async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
            Ok(())
        }
        fn register_tasks(_tasks: &mut Tasks) {}
        #[cfg(feature = "with-db")]
        async fn truncate(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }
        #[cfg(feature = "with-db")]
        async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
            Ok(())
        }
    }

    let cfg = tests_cfg::config::test_config();
    let ctx = boot::create_context::<SupervisedDaemonsApp>(&Environment::Test, cfg)
        .await
        .unwrap();
    ctx.shared_store.insert(Arc::clone(&fail_gen1));
    ctx.shared_store.insert((
        Arc::clone(&gen2_entered),
        Arc::clone(&release_gen2_ready),
        Arc::clone(&degrade_attempts),
    ));

    let boot = boot::run_app::<SupervisedDaemonsApp>(&StartMode::ServerOnly, ctx)
        .await
        .expect("boot succeeds once gen 1 marks ready");
    let router = boot.router.clone().unwrap();

    // Initially ready (200)
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/_readiness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Crash gen 1 -> gen 2 starts but waits before mark_ready -> /_readiness MUST return 503
    fail_gen1.notify_waiters();
    tokio::time::timeout(Duration::from_secs(2), gen2_entered.notified())
        .await
        .expect("gen 2 started after backoff");

    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/_readiness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Allow gen 2 to mark_ready -> /_readiness returns to 200
    release_gen2_ready.notify_waiters();
    let mut back_to_ok = false;
    for _ in 0..40 {
        let res = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_readiness")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if res.status() == StatusCode::OK {
            back_to_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        back_to_ok,
        "/_readiness must recover to 200 once gen 2 marks ready"
    );

    // Verify Degrade sidecar stopped after initial + 1 restart = 2 attempts without crashing app
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(degrade_attempts.load(Ordering::Acquire), 2);
    assert!(!boot.app_context.runtime.has_fatal_fault());

    boot.app_context
        .runtime
        .shutdown_standalone(&boot.app_context)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fatal_daemon_in_worker_only_mode_triggers_on_shutdown_and_returns_error() {
    let on_shutdown_called = Arc::new(AtomicBool::new(false));

    struct FatalWorkerApp;

    #[async_trait]
    impl Hooks for FatalWorkerApp {
        fn app_name() -> &'static str {
            "fatal_worker_app"
        }
        async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
            let ctx = boot::create_context::<Self>(env, config).await?;
            boot::run_app::<Self>(&mode, ctx).await
        }
        async fn register_runtime(reg: &mut RuntimeRegistry<'_>, _ctx: &AppContext) -> Result<()> {
            reg.add_daemon(
                "fatal_job",
                DaemonPolicy::new().mode(SupervisionMode::Fatal),
                |_dctx| async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Err(Error::Worker("unrecoverable fatal error".into()))
                },
            )
            .await?;
            Ok(())
        }
        fn routes(_ctx: &AppContext) -> AppRoutes {
            AppRoutes::empty()
        }
        async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
            Ok(())
        }
        fn register_tasks(_tasks: &mut Tasks) {}
        #[cfg(feature = "with-db")]
        async fn truncate(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }
        #[cfg(feature = "with-db")]
        async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
            Ok(())
        }
        async fn on_shutdown(ctx: &AppContext) {
            if let Some(flag) = ctx.shared_store.get::<Arc<AtomicBool>>() {
                flag.store(true, Ordering::Release);
            }
        }
    }

    let mut cfg = tests_cfg::config::test_config();
    cfg.workers.mode = WorkerMode::BackgroundAsync;
    let ctx = boot::create_context::<FatalWorkerApp>(&Environment::Test, cfg)
        .await
        .unwrap();
    ctx.shared_store.insert(Arc::clone(&on_shutdown_called));

    let boot = boot::run_app::<FatalWorkerApp>(&StartMode::WorkerOnly { tags: vec![] }, ctx)
        .await
        .unwrap();

    let res = tokio::time::timeout(
        Duration::from_secs(3),
        boot::start::<FatalWorkerApp>(
            boot,
            ServeParams {
                port: 0,
                binding: "127.0.0.1".to_string(),
            },
            true,
        ),
    )
    .await
    .expect("boot::start finishes promptly on fatal daemon");

    assert!(
        matches!(res, Err(Error::Worker(ref msg)) if msg.contains("fatal_job")),
        "expected fatal daemon error, got: {res:?}"
    );
    assert!(
        on_shutdown_called.load(Ordering::Acquire),
        "WorkerOnly mode must invoke Hooks::on_shutdown"
    );
}

// ============================================================================
// Test 4: In-flight HTTP Drain & Strict Reverse Shutdown Order (F04 / PIPI-011)
// ============================================================================

struct DrainJob {
    done: Arc<AtomicBool>,
}

#[async_trait]
impl BackgroundWorker<()> for DrainJob {
    fn build(ctx: &AppContext) -> Self {
        Self {
            done: ctx
                .shared_store
                .get::<Arc<AtomicBool>>()
                .expect("drain job flag in shared_store"),
        }
    }
    async fn perform(&self, (): ()) -> Result<()> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        self.done.store(true, Ordering::Release);
        Ok(())
    }
}

#[derive(Actor)]
#[actor(on_stop = Self::record_stop)]
struct OrderedActor {
    label: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl OrderedActor {
    fn record_stop(&mut self, _reason: &StopReason, _ctx: &mut ActorCtx<'_, Self>) {
        self.log.lock().unwrap().push(self.label.to_string());
    }
}

#[messages]
impl OrderedActor {
    fn ping(&self) -> &'static str {
        self.label
    }
}

impl NamedActor for OrderedActor {
    const PATH: &'static str = "pipi/app/actor_b";
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inflight_http_drain_and_strict_reverse_shutdown_order() {
    let stop_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let async_job_done = Arc::new(AtomicBool::new(false));
    let known_hash = hash::hash_password("drain-pass").unwrap();

    #[derive(Clone)]
    struct DrainState {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        known_hash: String,
    }

    struct DrainOrderApp;

    #[async_trait]
    impl Hooks for DrainOrderApp {
        fn app_name() -> &'static str {
            "drain_order_app"
        }
        async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
            let ctx = boot::create_context::<Self>(env, config).await?;
            boot::run_app::<Self>(&mode, ctx).await
        }
        async fn register_runtime(reg: &mut RuntimeRegistry<'_>, ctx: &AppContext) -> Result<()> {
            let log = ctx.shared_store.get::<Arc<Mutex<Vec<String>>>>().unwrap();
            let log_a = Arc::clone(&log);
            let log_b = Arc::clone(&log);
            reg.spawn_service("actor_a", move || OrderedActor {
                label: "actor_a",
                log: Arc::clone(&log_a),
            })
            .await?;
            reg.spawn_service("actor_b", move || OrderedActor {
                label: "actor_b",
                log: Arc::clone(&log_b),
            })
            .await?;
            Ok(())
        }
        fn routes(_ctx: &AppContext) -> AppRoutes {
            async fn slow_work(
                State(ctx): State<AppContext>,
                ActorHandle(actor_b): ActorHandle<OrderedActor>,
            ) -> Result<Response> {
                let st = ctx.shared_store.get::<DrainState>().unwrap();
                st.entered.notify_waiters();
                st.release.notified().await;

                // While HTTP is draining, compute gate, async_jobs, and app actors MUST stay live!
                let ok = hash::verify_password_async(&ctx, "drain-pass", &st.known_hash).await?;
                assert!(ok);
                let label = actor_b.call(Ping).await.map_err(Error::from_call_error)?;
                assert_eq!(label, "actor_b");
                DrainJob::perform_later(&ctx, ()).await?;

                format::json(json!({ "ok": true }))
            }
            AppRoutes::empty()
                .add_route(monitoring::routes())
                .add_route(Routes::new().add("/work", get(slow_work)))
        }
        async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
            Ok(())
        }
        fn register_tasks(_tasks: &mut Tasks) {}
        #[cfg(feature = "with-db")]
        async fn truncate(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }
        #[cfg(feature = "with-db")]
        async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
            Ok(())
        }
        async fn on_shutdown(ctx: &AppContext) {
            if let Some(log) = ctx.shared_store.get::<Arc<Mutex<Vec<String>>>>() {
                log.lock().unwrap().push("hooks_on_shutdown".to_string());
            }
        }
    }

    let mut cfg = tests_cfg::config::test_config();
    cfg.workers.mode = WorkerMode::BackgroundAsync;
    let ctx = boot::create_context::<DrainOrderApp>(&Environment::Test, cfg)
        .await
        .unwrap();
    ctx.shared_store.insert(Arc::clone(&stop_log));
    ctx.shared_store.insert(Arc::clone(&async_job_done));
    ctx.shared_store.insert(DrainState {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        known_hash,
    });

    let boot = boot::run_app::<DrainOrderApp>(&StartMode::ServerOnly, ctx)
        .await
        .unwrap();
    let app_ctx = boot.app_context.clone();
    let port = get_available_port().await;

    let server_task = tokio::spawn(async move {
        boot::start::<DrainOrderApp>(
            boot,
            ServeParams {
                port,
                binding: "127.0.0.1".to_string(),
            },
            true,
        )
        .await
    });

    // Wait until server is listening and send in-flight /work request
    let work_url = format!("http://127.0.0.1:{port}/work");
    let client = reqwest::Client::new();
    let req_task = tokio::spawn({
        let client = client.clone();
        async move {
            for _ in 0..30 {
                match client.get(&work_url).send().await {
                    Ok(resp) => return resp,
                    Err(_) => tokio::time::sleep(Duration::from_millis(15)).await,
                }
            }
            panic!("failed to connect to test server");
        }
    });

    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("/work entered handler");

    // Trigger shutdown mid-request -> phase immediately transitions to Quiescing (not ready)
    app_ctx.runtime.request_shutdown();
    for _ in 0..40 {
        if app_ctx.runtime.phase() == LifecyclePhase::Quiescing {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(app_ctx.runtime.phase(), LifecyclePhase::Quiescing);
    assert!(!app_ctx.runtime.is_ready());

    // Release in-flight HTTP request -> must complete 200 OK using compute + app actor + async job
    release.notify_waiters();
    let resp = tokio::time::timeout(Duration::from_secs(3), req_task)
        .await
        .expect("in-flight HTTP request finishes")
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Await server full shutdown
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("server completes graceful shutdown")
        .unwrap()
        .expect("clean shutdown result");

    assert!(
        async_job_done.load(Ordering::Acquire),
        "BackgroundAsync job submitted by draining HTTP request must drain before exit"
    );
    assert_eq!(
        *stop_log.lock().unwrap(),
        vec![
            "actor_b".to_string(),
            "actor_a".to_string(),
            "hooks_on_shutdown".to_string(),
        ],
        "actors must stop in strict reverse order before Hooks::on_shutdown"
    );
}

// ============================================================================
// Test 5: Bounded Argon2 ComputeGate & Cancellation Permit Safety (F11 / PIPI-038)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compute_gate_bounds_and_cancellation_permit_safety() {
    let mut cfg = tests_cfg::config::test_config();
    cfg.runtime.compute.max_concurrency = Some(2);
    cfg.runtime.compute.max_pending = 2;
    cfg.runtime.compute.max_password_bytes = 64;

    let ctx = boot::create_context::<DualModeApp>(&Environment::Test, cfg)
        .await
        .unwrap();

    // 1. Real Argon2 async hash & verify
    let hashed = hash::hash_password_async(&ctx, "super-secret-pass")
        .await
        .expect("async hash succeeds");
    assert!(
        hash::verify_password_async(&ctx, "super-secret-pass", &hashed)
            .await
            .unwrap()
    );
    assert!(!hash::verify_password_async(&ctx, "wrong-pass", &hashed)
        .await
        .unwrap());

    // 2. Oversized password rejected immediately with 400 BadRequest
    let huge = "a".repeat(65);
    assert!(matches!(
        hash::hash_password_async(&ctx, &huge).await,
        Err(Error::BadRequest(_))
    ));

    // 3. Saturation & cancellation permit safety
    let active = Arc::new(AtomicUsize::new(0));
    let max_seen = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(std::sync::Barrier::new(3)); // 2 blocking threads + main test
    let release = Arc::new(std::sync::Barrier::new(3));

    let spawn_blocked = |ctx: &AppContext,
                         active: Arc<AtomicUsize>,
                         max_seen: Arc<AtomicUsize>,
                         entered: Arc<std::sync::Barrier>,
                         release: Arc<std::sync::Barrier>| {
        let compute = ctx.runtime.compute().clone();
        tokio::spawn(async move {
            compute
                .run_blocking(move || {
                    let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_seen.fetch_max(cur, Ordering::AcqRel);
                    entered.wait();
                    release.wait();
                    active.fetch_sub(1, Ordering::AcqRel);
                    Ok(())
                })
                .await
        })
    };

    let t1 = spawn_blocked(
        &ctx,
        Arc::clone(&active),
        Arc::clone(&max_seen),
        Arc::clone(&entered),
        Arc::clone(&release),
    );
    let t2 = spawn_blocked(
        &ctx,
        Arc::clone(&active),
        Arc::clone(&max_seen),
        Arc::clone(&entered),
        Arc::clone(&release),
    );
    // Wait on a blocking thread until both in-flight slots are actively running on OS threads
    tokio::task::spawn_blocking({
        let entered = Arc::clone(&entered);
        move || entered.wait()
    })
    .await
    .unwrap();
    assert_eq!(active.load(Ordering::Acquire), 2);

    // Fill the 2 pending queue slots
    let pending_started = Arc::new(AtomicUsize::new(0));
    let make_pending = |ctx: &AppContext,
                        active: Arc<AtomicUsize>,
                        max_seen: Arc<AtomicUsize>,
                        pending_started: Arc<AtomicUsize>| {
        let compute = ctx.runtime.compute().clone();
        tokio::spawn(async move {
            compute
                .run_blocking(move || {
                    let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_seen.fetch_max(cur, Ordering::AcqRel);
                    pending_started.fetch_add(1, Ordering::AcqRel);
                    active.fetch_sub(1, Ordering::AcqRel);
                    Ok(())
                })
                .await
        })
    };
    let p1 = make_pending(
        &ctx,
        Arc::clone(&active),
        Arc::clone(&max_seen),
        Arc::clone(&pending_started),
    );
    let p2 = make_pending(
        &ctx,
        Arc::clone(&active),
        Arc::clone(&max_seen),
        Arc::clone(&pending_started),
    );

    // Wait until both pending requests are queued inside ComputeGateActor (outstanding == 4)
    for _ in 0..40 {
        if ctx.runtime.compute().outstanding_count() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(ctx.runtime.compute().outstanding_count(), 4);

    // 5th concurrent request MUST fast-reject with Error::Overloaded
    let overflow = ctx.runtime.compute().run_blocking(|| Ok(42)).await;
    assert!(
        matches!(overflow, Err(Error::Overloaded(_))),
        "expected Overloaded when max_pending reached, got {overflow:?}"
    );

    // Cancel caller t1 while its blocking thread is STILL blocked on `release`:
    // cancelling the caller MUST NOT release a concurrency permit prematurely!
    t1.abort();
    let _ = t1.await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        pending_started.load(Ordering::Acquire),
        0,
        "pending work must NOT start while canceled caller's blocking task still holds OS thread"
    );
    assert_eq!(max_seen.load(Ordering::Acquire), 2);

    // Release both blocking threads -> pending jobs execute cleanly without ever exceeding concurrency 2
    tokio::task::spawn_blocking(move || release.wait())
        .await
        .unwrap();
    t2.await.unwrap().unwrap();
    p1.await.unwrap().unwrap();
    p2.await.unwrap().unwrap();
    assert_eq!(pending_started.load(Ordering::Acquire), 2);
    assert!(
        max_seen.load(Ordering::Acquire) <= 2,
        "active blocking concurrency must never exceed max_concurrency (2)"
    );

    ctx.runtime.shutdown_standalone(&ctx).await;
}

// ============================================================================
// Test 6: Bounded BackgroundAsync Pool, Backpressure, Panic Isolation, & Drain
// ============================================================================

#[derive(Clone, serde::Serialize)]
enum AsyncAction {
    Block,
    Panic,
    Record,
}

#[derive(Clone)]
struct AsyncTestHooks {
    started: Arc<Notify>,
    release: Arc<Notify>,
    counter: Arc<AtomicUsize>,
    done: Arc<Notify>,
}

struct ControlledAsyncWorker {
    hooks: AsyncTestHooks,
}

#[async_trait]
impl BackgroundWorker<AsyncAction> for ControlledAsyncWorker {
    fn build(ctx: &AppContext) -> Self {
        Self {
            hooks: ctx
                .shared_store
                .get::<AsyncTestHooks>()
                .expect("async test hooks registered"),
        }
    }

    async fn perform(&self, action: AsyncAction) -> Result<()> {
        match action {
            AsyncAction::Block => {
                self.hooks.started.notify_waiters();
                self.hooks.release.notified().await;
                Ok(())
            }
            AsyncAction::Panic => {
                panic!("simulated background async job panic");
            }
            AsyncAction::Record => {
                self.hooks.counter.fetch_add(1, Ordering::AcqRel);
                self.hooks.done.notify_waiters();
                Ok(())
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_async_pool_backpressure_panic_isolation_and_drain() {
    let mut cfg = tests_cfg::config::test_config();
    cfg.workers.mode = WorkerMode::BackgroundAsync;
    cfg.runtime.async_jobs.concurrency = Some(1);
    cfg.runtime.async_jobs.mailbox_capacity = 2;

    let ctx = boot::create_context::<DualModeApp>(&Environment::Test, cfg)
        .await
        .unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let counter = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(Notify::new());
    ctx.shared_store.insert(AsyncTestHooks {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        counter: Arc::clone(&counter),
        done: Arc::clone(&done),
    });

    // 1. Occupy the single worker with a blocking job
    ControlledAsyncWorker::perform_later(&ctx, AsyncAction::Block)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();

    // 2. Fill the bounded mailbox (capacity = 2): one panicking job + one healthy sibling job!
    ControlledAsyncWorker::perform_later(&ctx, AsyncAction::Panic)
        .await
        .unwrap();
    ControlledAsyncWorker::perform_later(&ctx, AsyncAction::Record)
        .await
        .unwrap();

    // 3. Next non-blocking submission MUST fail fast with Error::Overloaded
    let overloaded = ControlledAsyncWorker::perform_later(&ctx, AsyncAction::Record).await;
    assert!(
        matches!(overloaded, Err(Error::Overloaded(_))),
        "expected Overloaded when async worker mailbox full, got {overloaded:?}"
    );

    // 4. Backpressure wait submission succeeds once the blocking job releases
    let wait_task = tokio::spawn({
        let ctx = ctx.clone();
        async move {
            ControlledAsyncWorker::perform_later_wait(
                &ctx,
                AsyncAction::Record,
                Duration::from_secs(3),
            )
            .await
        }
    });

    release.notify_waiters();
    wait_task
        .await
        .unwrap()
        .expect("perform_later_wait succeeds");

    // 5. Even though job #2 panicked, PreserveRef handed sibling job #3 + wait job #4 to the
    // restarted worker! Drain ensures both complete before shutdown returns.
    ctx.runtime.shutdown_standalone(&ctx).await;
    assert_eq!(
        counter.load(Ordering::Acquire),
        2,
        "panicking job must not drop queued sibling jobs and shutdown must drain accepted jobs"
    );
}

// ============================================================================
// Test 7: Actor-Based Cron Scheduler (SkipIfRunning, QueueNext, Subprocess)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_overlap_policies_and_subprocess_cancellation() {
    let skip_runs = Arc::new(AtomicUsize::new(0));
    let skip_max_conc = Arc::new(AtomicUsize::new(0));
    let queue_runs = Arc::new(AtomicUsize::new(0));
    let queue_max_conc = Arc::new(AtomicUsize::new(0));
    let queue_second_done = Arc::new(Notify::new());

    struct CronTestApp;

    #[async_trait]
    impl Hooks for CronTestApp {
        fn app_name() -> &'static str {
            "cron_test_app"
        }
        async fn boot(mode: StartMode, env: &Environment, config: Config) -> Result<BootResult> {
            let ctx = boot::create_context::<Self>(env, config).await?;
            boot::run_app::<Self>(&mode, ctx).await
        }
        async fn register_runtime(reg: &mut RuntimeRegistry<'_>, ctx: &AppContext) -> Result<()> {
            let (s_runs, s_max, q_runs, q_max, q_done) = ctx
                .shared_store
                .get::<(
                    Arc<AtomicUsize>,
                    Arc<AtomicUsize>,
                    Arc<AtomicUsize>,
                    Arc<AtomicUsize>,
                    Arc<Notify>,
                )>()
                .unwrap();

            let s_active = Arc::new(AtomicUsize::new(0));
            reg.add_cron(
                "skip_job",
                "* * * * * *",
                CronJobOptions::new()
                    .overlap(OverlapPolicy::SkipIfRunning)
                    .run_on_start(true),
                move |_cctx| {
                    let s_runs = Arc::clone(&s_runs);
                    let s_max = Arc::clone(&s_max);
                    let s_active = Arc::clone(&s_active);
                    async move {
                        let cur = s_active.fetch_add(1, Ordering::AcqRel) + 1;
                        s_max.fetch_max(cur, Ordering::AcqRel);
                        s_runs.fetch_add(1, Ordering::AcqRel);
                        tokio::time::sleep(Duration::from_millis(1400)).await;
                        s_active.fetch_sub(1, Ordering::AcqRel);
                        Ok(())
                    }
                },
            )?;

            let q_active = Arc::new(AtomicUsize::new(0));
            reg.add_cron(
                "queue_job",
                "* * * * * *",
                CronJobOptions::new()
                    .overlap(OverlapPolicy::QueueNext)
                    .run_on_start(true),
                move |_cctx| {
                    let q_runs = Arc::clone(&q_runs);
                    let q_max = Arc::clone(&q_max);
                    let q_active = Arc::clone(&q_active);
                    let q_done = Arc::clone(&q_done);
                    async move {
                        let cur = q_active.fetch_add(1, Ordering::AcqRel) + 1;
                        q_max.fetch_max(cur, Ordering::AcqRel);
                        let run_idx = q_runs.fetch_add(1, Ordering::AcqRel) + 1;
                        if run_idx == 1 {
                            tokio::time::sleep(Duration::from_millis(1200)).await;
                        } else {
                            q_done.notify_waiters();
                        }
                        q_active.fetch_sub(1, Ordering::AcqRel);
                        Ok(())
                    }
                },
            )?;
            Ok(())
        }
        fn routes(_ctx: &AppContext) -> AppRoutes {
            AppRoutes::empty()
        }
        async fn connect_workers(_ctx: &AppContext, _queue: &Queue) -> Result<()> {
            Ok(())
        }
        fn register_tasks(_tasks: &mut Tasks) {}
        #[cfg(feature = "with-db")]
        async fn truncate(_ctx: &AppContext) -> Result<()> {
            Ok(())
        }
        #[cfg(feature = "with-db")]
        async fn seed(_ctx: &AppContext, _path: &Path) -> Result<()> {
            Ok(())
        }
    }

    let mut cfg = tests_cfg::config::test_config();
    cfg.workers.mode = WorkerMode::BackgroundAsync;
    // Include a long-sleeping config shell job to also verify clean cancellation (`kill_on_drop`)
    cfg.scheduler = Some(pipi::scheduler::Config {
        jobs: std::collections::HashMap::from([(
            "long sleep job".to_string(),
            pipi::scheduler::Job {
                run: "sleep 30".to_string(),
                shell: true,
                run_on_start: true,
                cron: "0 0 * * * * *".to_string(),
                tags: None,
                output: Some(pipi::scheduler::Output::Silent),
            },
        )]),
        output: pipi::scheduler::Output::Silent,
    });
    let ctx = boot::create_context::<CronTestApp>(&Environment::Test, cfg)
        .await
        .unwrap();
    ctx.shared_store.insert((
        Arc::clone(&skip_runs),
        Arc::clone(&skip_max_conc),
        Arc::clone(&queue_runs),
        Arc::clone(&queue_max_conc),
        Arc::clone(&queue_second_done),
    ));

    let boot = boot::run_app::<CronTestApp>(&StartMode::All, ctx)
        .await
        .unwrap();
    let app_ctx = boot.app_context.clone();
    let port = get_available_port().await;

    let run_task = tokio::spawn(async move {
        boot::start::<CronTestApp>(
            boot,
            ServeParams {
                port,
                binding: "127.0.0.1".to_string(),
            },
            true,
        )
        .await
    });

    // Wait for QueueNext's coalesced 2nd run to execute right after the 1.2s 1st run finishes
    tokio::time::timeout(Duration::from_secs(4), queue_second_done.notified())
        .await
        .expect("QueueNext follow-up run must execute after run 1");

    assert_eq!(skip_max_conc.load(Ordering::Acquire), 1);
    assert_eq!(queue_max_conc.load(Ordering::Acquire), 1);
    assert_eq!(
        skip_runs.load(Ordering::Acquire),
        1,
        "SkipIfRunning must have skipped the overlapping 1s tick"
    );
    assert!(queue_runs.load(Ordering::Acquire) >= 2);

    // Trigger shutdown -> must kill `sleep 30` child subprocess promptly and exit well under 2s!
    let shutdown_start = std::time::Instant::now();
    app_ctx.runtime.request_shutdown();
    tokio::time::timeout(Duration::from_secs(3), run_task)
        .await
        .expect("shutdown completes promptly despite sleep 30 subprocess")
        .unwrap()
        .expect("clean boot::start exit");
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(2),
        "subprocess cancellation took too long: {:?}",
        shutdown_start.elapsed()
    );
}

// ============================================================================
// Test 8: /_health Endpoint Detects Actor Deadlock Cycle via Taozi Tarjan SCC
// ============================================================================

#[derive(Actor)]
struct DeadlockPeer {
    peer: Option<ActorRef<DeadlockPeer>>,
    barrier: Arc<Barrier>,
}

#[messages]
impl DeadlockPeer {
    fn set_peer(&mut self, peer: ActorRef<DeadlockPeer>) {
        self.peer = Some(peer);
    }

    fn peer_ping(&self) -> bool {
        true
    }

    #[message(async)]
    async fn call_peer_in_cycle(&mut self, timeout_ms: u64) -> bool {
        self.barrier.wait().await;
        if let Some(peer) = self.peer.clone() {
            peer.call_timeout(PeerPing, Duration::from_millis(timeout_ms))
                .await
                .is_ok()
        } else {
            false
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_endpoint_detects_actor_deadlock_cycle() {
    let ctx = tests_cfg::app::get_app_context().await;
    let router = Router::new()
        .route("/_health", get(monitoring::health))
        .with_state(ctx.clone());

    let barrier = Arc::new(Barrier::new(2));
    let a = ctx
        .actors
        .spawn(
            {
                let b = Arc::clone(&barrier);
                move || DeadlockPeer {
                    peer: None,
                    barrier: Arc::clone(&b),
                }
            },
            SpawnOptions::new().with_name("dl_a"),
        )
        .await
        .unwrap();
    let b = ctx
        .actors
        .spawn(
            {
                let b = Arc::clone(&barrier);
                move || DeadlockPeer {
                    peer: None,
                    barrier: Arc::clone(&b),
                }
            },
            SpawnOptions::new().with_name("dl_b"),
        )
        .await
        .unwrap();

    let ref_a = ctx.actors.actor_ref::<DeadlockPeer>("dl_a").unwrap();
    let ref_b = ctx.actors.actor_ref::<DeadlockPeer>("dl_b").unwrap();
    a.call(SetPeer { peer: ref_b }).await.unwrap();
    b.call(SetPeer { peer: ref_a }).await.unwrap();

    // Healthy before cycle
    let res = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/_health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Induce bounded 700ms 2-actor wait cycle
    let t_a = tokio::spawn(async move { a.call_async(CallPeerInCycle { timeout_ms: 700 }).await });
    let t_b = tokio::spawn(async move { b.call_async(CallPeerInCycle { timeout_ms: 700 }).await });

    let mut detected_503 = false;
    for _ in 0..40 {
        let res = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if res.status() == StatusCode::SERVICE_UNAVAILABLE {
            detected_503 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        detected_503,
        "/_health must detect Taozi actor deadlock cycle and return 503"
    );

    // Wait for bounded cycle to time out and verify /_health recovers to 200
    let _ = t_a.await;
    let _ = t_b.await;
    let res = router
        .oneshot(
            Request::builder()
                .uri("/_health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    ctx.runtime.shutdown_standalone(&ctx).await;
}
