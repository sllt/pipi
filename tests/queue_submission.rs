//! Regression coverage for PIPI-001, without external queue services.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use async_trait::async_trait;
use pipi::{
    app::AppContext,
    bgworker::{self, BackgroundWorker, Queue},
    config::WorkerMode,
    tests_cfg, Error, Result,
};
use rstest::rstest;
use tokio::sync::Notify;

#[derive(Default)]
struct ExecutionState {
    calls: AtomicUsize,
    completed: Notify,
}

struct TestWorker {
    state: Arc<ExecutionState>,
}

#[async_trait]
impl BackgroundWorker<bool> for TestWorker {
    fn tags() -> Vec<String> {
        vec!["regression".to_string()]
    }

    fn build(ctx: &AppContext) -> Self {
        Self {
            state: ctx
                .shared_store
                .get::<Arc<ExecutionState>>()
                .expect("execution state registered"),
        }
    }

    async fn perform(&self, fail: bool) -> Result<()> {
        self.state.calls.fetch_add(1, Ordering::SeqCst);
        self.state.completed.notify_one();
        if fail {
            return Err(Error::Worker("foreground failure".to_string()));
        }
        Ok(())
    }
}

async fn worker_context(mode: WorkerMode) -> (AppContext, Arc<ExecutionState>) {
    let mut ctx = tests_cfg::app::get_app_context().await;
    ctx.config.workers.mode = mode;
    let state = Arc::new(ExecutionState::default());
    ctx.shared_store.insert(state.clone());
    (ctx, state)
}

#[tokio::test]
async fn empty_queue_rejects_enqueue() {
    let result = Queue::None
        .enqueue("TestWorker".to_string(), None, false, None)
        .await;

    assert!(matches!(result, Err(Error::QueueProviderMissing)));
}

#[rstest]
#[tokio::test]
async fn queue_mode_rejects_missing_provider(#[values(false, true)] placeholder: bool) {
    let (mut ctx, state) = worker_context(WorkerMode::BackgroundQueue).await;
    if placeholder {
        ctx.queue_provider = Some(Arc::new(Queue::None));
    }

    let result = TestWorker::perform_later(&ctx, false).await;

    assert!(matches!(result, Err(Error::QueueProviderMissing)));
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn queue_mode_rejects_missing_configuration() {
    let mut config = tests_cfg::config::test_config();
    config.workers.mode = WorkerMode::BackgroundQueue;
    config.queue = None;

    let result = bgworker::create_queue_provider(&config).await;

    assert!(matches!(result, Err(Error::QueueProviderMissing)));
}

#[rstest]
#[case(WorkerMode::ForegroundBlocking)]
#[case(WorkerMode::BackgroundAsync)]
#[tokio::test]
async fn non_queue_modes_do_not_require_configuration(#[case] mode: WorkerMode) {
    let mut config = tests_cfg::config::test_config();
    config.workers.mode = mode;
    config.queue = None;

    let provider = bgworker::create_queue_provider(&config)
        .await
        .expect("non-queue mode does not need a provider");

    assert!(provider.is_none());
}

#[tokio::test]
async fn foreground_execution_preserves_results_without_a_queue() {
    let (ctx, state) = worker_context(WorkerMode::ForegroundBlocking).await;

    TestWorker::perform_later(&ctx, false)
        .await
        .expect("foreground execution succeeds");
    assert_eq!(state.calls.load(Ordering::SeqCst), 1);

    let result = TestWorker::perform_later(&ctx, true).await;
    assert!(matches!(result, Err(Error::Worker(message)) if message == "foreground failure"));
    assert_eq!(state.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn background_async_executes_without_a_queue() {
    let (ctx, state) = worker_context(WorkerMode::BackgroundAsync).await;

    TestWorker::perform_later(&ctx, false)
        .await
        .expect("background execution accepted");
    tokio::time::timeout(Duration::from_secs(2), state.completed.notified())
        .await
        .expect("background worker finishes");

    assert_eq!(state.calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "bg_sqlt")]
#[tokio::test]
async fn valid_queue_persists_payload_and_propagates_provider_errors() {
    use pipi::config::{QueueConfig, SqliteQueueConfig};

    let (mut ctx, state) = worker_context(WorkerMode::BackgroundQueue).await;
    ctx.config.queue = Some(QueueConfig::Sqlite(SqliteQueueConfig {
        uri: "sqlite::memory:".to_string(),
        dangerously_flush: false,
        enable_logging: false,
        min_connections: 1,
        max_connections: 1,
        connect_timeout: 2_000,
        idle_timeout: 60_000,
        poll_interval_sec: 1,
        num_workers: 1,
    }));
    ctx.queue_provider = bgworker::create_queue_provider(&ctx.config)
        .await
        .expect("create SQLite provider");
    let queue = ctx.queue_provider.as_ref().expect("provider exists");
    queue.setup().await.expect("create queue table");

    TestWorker::perform_later(&ctx, false)
        .await
        .expect("job enqueued");

    let Queue::Sqlite(pool, _, _, _) = queue.as_ref() else {
        panic!("expected SQLite provider");
    };
    let (name, payload, tags): (String, String, String) =
        sqlx::query_as("SELECT name, task_data, tags FROM sqlt_pipi_queue")
            .fetch_one(pool)
            .await
            .expect("read queued job");
    assert_eq!(name, TestWorker::class_name());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        false
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&tags).unwrap(),
        serde_json::json!(["regression"])
    );
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);

    pool.close().await;
    assert!(TestWorker::perform_later(&ctx, false).await.is_err());
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);
}
