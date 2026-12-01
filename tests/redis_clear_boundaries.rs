//! PIPI-023 safety regressions. Each test gets its own disposable Redis container.
#![cfg(all(feature = "bg_redis", feature = "cache_redis"))]

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use bb8_redis::{bb8::Pool, RedisConnectionManager};
use pipi::{
    app::AppContext,
    bgworker::{self, redis as queue, BackgroundWorker, JobStatus, Queue},
    cache::{drivers::redis as cache, CacheError},
    config::{QueueConfig, RedisCacheConfig, RedisQueueConfig},
};
use redis::{aio::MultiplexedConnection, AsyncCommands, Client};
#[path = "../src/tests_cfg/redis.rs"]
mod redis_fixture;
use redis_fixture::setup_redis_container;
use rstest::rstest;
use testcontainers::{ContainerAsync, GenericImage};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

async fn setup() -> (RedisCacheConfig, Client, ContainerAsync<GenericImage>) {
    let (uri, container) = setup_redis_container().await;
    let client = Client::open(uri.clone()).expect("client");
    (RedisCacheConfig { uri, max_size: 2 }, client, container)
}

async fn connection(client: &Client) -> MultiplexedConnection {
    client
        .get_multiplexed_async_connection()
        .await
        .expect("connection")
}

// KEYS is used only to compare complete snapshots of a small, isolated fixture.
async fn snapshot(conn: &mut MultiplexedConnection) -> BTreeMap<String, Vec<u8>> {
    let keys: Vec<String> = conn.keys("*").await.expect("fixture keys");
    let mut values = BTreeMap::new();
    for key in keys {
        let dump: Vec<u8> = redis::cmd("DUMP")
            .arg(&key)
            .query_async(conn)
            .await
            .expect("dump");
        values.insert(key, dump);
    }
    values
}

async fn seed_mixed_data(client: &Client) {
    queue::enqueue(client, "Fixture".into(), None, "payload", None)
        .await
        .expect("enqueue");
    let mut conn = connection(client).await;
    let id: String = conn.lindex("queue:default", 0).await.expect("queued id");
    let job: String = conn.get(format!("job:{id}")).await.expect("job data");
    let _: () = redis::pipe()
        .set("unrelated", "keep me")
        .set("job:foreign", job)
        .rpush("queue:other-app", "foreign")
        .sadd("processing:other-app", "foreign")
        .sadd("failed:other-app", "foreign")
        .sadd("cancelled:other-app", "foreign")
        .query_async(&mut conn)
        .await
        .expect("seed mixed data");
}

#[tokio::test]
async fn legacy_cache_clear_refuses_without_touching_any_data() {
    let (config, client, _container) = setup().await;
    seed_mixed_data(&client).await;
    let legacy = cache::new(&config).await.expect("legacy cache");
    legacy
        .driver
        .insert("legacy-cache", "old data")
        .await
        .expect("insert");
    let scoped = cache::new_namespaced(&config, "app:prod")
        .await
        .expect("scoped cache");
    scoped
        .driver
        .insert("key", "new data")
        .await
        .expect("insert");
    let mut conn = connection(&client).await;
    let before = snapshot(&mut conn).await;

    let error = legacy.clear().await.expect_err("legacy clear must fail");

    assert!(error.to_string().contains("no ownership namespace"));
    assert_eq!(before, snapshot(&mut conn).await);
    assert_eq!(
        legacy.driver.get("legacy-cache").await.unwrap().as_deref(),
        Some("old data")
    );
}

#[rstest]
#[case("all")]
#[case("status")]
#[case("age")]
#[tokio::test]
async fn legacy_queue_clear_refuses_all_bulk_entrypoints(#[case] operation: &str) {
    let (config, client, _container) = setup().await;
    seed_mixed_data(&client).await;
    let cache = cache::new_namespaced(&config, "app:prod")
        .await
        .expect("cache");
    cache
        .driver
        .insert("key", "cache data")
        .await
        .expect("insert");
    let mut conn = connection(&client).await;
    let before = snapshot(&mut conn).await;

    let result = match operation {
        "all" => queue::clear(&client).await,
        "status" => queue::clear_by_status(&client, vec![JobStatus::Queued]).await,
        "age" => queue::clear_jobs_older_than(&client, -1, None).await,
        _ => unreachable!(),
    };

    assert!(result
        .unwrap_err()
        .to_string()
        .contains("no application ownership namespace"));
    assert_eq!(before, snapshot(&mut conn).await);
}

#[tokio::test]
async fn startup_flush_is_refused_without_losing_jobs() {
    let (config, client, _container) = setup().await;
    seed_mixed_data(&client).await;
    let provider = Queue::Redis(
        client.clone(),
        Arc::new(tokio::sync::Mutex::new(queue::JobRegistry::new())),
        queue::RunOpts {
            num_workers: 1,
            poll_interval_sec: 1,
            queues: None,
        },
        CancellationToken::new(),
    );
    let mut config = RedisQueueConfig {
        uri: config.uri,
        dangerously_flush: false,
        queues: None,
        num_workers: 1,
    };
    bgworker::converge(&provider, &QueueConfig::Redis(config.clone()))
        .await
        .expect("normal startup");
    let mut conn = connection(&client).await;
    let before = snapshot(&mut conn).await;
    config.dangerously_flush = true;

    let error = bgworker::converge(&provider, &QueueConfig::Redis(config))
        .await
        .expect_err("unsafe startup flush");

    assert!(error.to_string().contains("disable dangerously_flush"));
    assert_eq!(before, snapshot(&mut conn).await);
}

#[tokio::test]
async fn namespaced_cache_crud_ttl_and_legacy_keys_are_independent() {
    let (config, client, _container) = setup().await;
    let legacy = cache::new(&config).await.expect("legacy");
    legacy.driver.insert("key", "legacy").await.unwrap();
    let app = cache::new_namespaced(&config, "app:prod")
        .await
        .expect("app");
    let manager = RedisConnectionManager::new(config.uri.clone()).unwrap();
    let pool = Pool::builder().max_size(2).build(manager).await.unwrap();
    let other = cache::Redis::from_namespaced(pool, "other:prod").expect("other app");
    app.ping().await.unwrap();
    assert_eq!(
        app.driver.get("key").await.unwrap(),
        None,
        "no legacy fallback"
    );
    app.driver.insert("key", "app").await.unwrap();
    other.insert("key", "other").await.unwrap();
    assert_eq!(app.driver.get("key").await.unwrap().as_deref(), Some("app"));
    assert_eq!(other.get("key").await.unwrap().as_deref(), Some("other"));
    app.driver.remove("key").await.unwrap();
    assert!(!app.contains_key("key").await.unwrap());
    assert_eq!(other.get("key").await.unwrap().as_deref(), Some("other"));

    app.driver
        .insert_with_expiry("expires", "value", Duration::from_secs(60))
        .await
        .unwrap();
    let mut conn = connection(&client).await;
    let ttl: i64 = conn.pttl("pipi:cache:v1:8:app:prod:expires").await.unwrap();
    assert!(ttl > 0 && ttl <= 60_000);
    app.clear().await.unwrap();
    app.clear().await.expect("repeated clearing is safe");
    assert!(!app.contains_key("expires").await.unwrap());
    assert_eq!(other.get("key").await.unwrap().as_deref(), Some("other"));
    assert_eq!(
        legacy.driver.get("key").await.unwrap().as_deref(),
        Some("legacy")
    );
}

#[rstest]
#[case("app*prod", "appXprod")]
#[case("app?prod", "appYprod")]
#[case("app[ab]prod", "appaprod")]
#[case(r"app\prod", "appprod")]
#[case("app:prod", "app:prod:child")]
#[case("订单:生产", "订单:测试")]
#[tokio::test]
async fn namespace_is_literal_not_a_glob_or_nested_prefix(
    #[case] namespace: &str,
    #[case] other_namespace: &str,
) {
    let (config, client, _container) = setup().await;
    seed_mixed_data(&client).await;
    let app = cache::new_namespaced(&config, namespace).await.unwrap();
    let other = cache::new_namespaced(&config, other_namespace)
        .await
        .unwrap();
    other.driver.insert("key", "keep other").await.unwrap();
    let mut conn = connection(&client).await;
    // A lookalike outside the reserved prefix must survive. A raw key INSIDE
    // that prefix belongs to this namespace regardless of who wrote it.
    let prefix = format!("pipi:cache:v1:{}:{namespace}:", namespace.len());
    let mut lookalike = format!(
        "pipi:cache:v1:{}:{other_namespace}:foreign",
        namespace.len()
    );
    if lookalike.starts_with(&prefix) {
        lookalike = format!(
            "pipi:cache:v1:{}:{other_namespace}:foreign",
            other_namespace.len()
        );
    }
    assert!(!lookalike.starts_with(&prefix));
    conn.set::<_, _, ()>(&lookalike, "keep foreign")
        .await
        .unwrap();
    let before = snapshot(&mut conn).await;
    app.driver.insert("key", "remove app").await.unwrap();

    app.clear().await.unwrap();

    assert!(!app.contains_key("key").await.unwrap());
    assert_eq!(before, snapshot(&mut conn).await);
}

#[tokio::test]
async fn clear_walks_multiple_scan_pages_without_touching_foreign_keys() {
    let (config, client, _container) = setup().await;
    seed_mixed_data(&client).await;
    let app = cache::new_namespaced(&config, "app:prod").await.unwrap();
    let other = cache::new_namespaced(&config, "other:prod").await.unwrap();
    for idx in 0..700 {
        other
            .driver
            .insert(&format!("key{idx}"), "keep")
            .await
            .unwrap();
    }
    let mut conn = connection(&client).await;
    let before = snapshot(&mut conn).await;
    for idx in 0..700 {
        app.driver
            .insert(&format!("key{idx}"), "remove")
            .await
            .unwrap();
    }

    app.clear().await.unwrap();

    assert_eq!(before, snapshot(&mut conn).await);
}

#[tokio::test]
async fn clear_propagates_redis_errors_instead_of_claiming_success() {
    let (config, client, _container) = setup().await;
    let app = cache::new_namespaced(&config, "app:prod").await.unwrap();
    app.driver.insert("key", "keep").await.unwrap();
    let mut conn = connection(&client).await;
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg("cache-test")
        .arg("on")
        .arg(">fixture-password")
        .arg("~*")
        .arg("+@all")
        .arg("-unlink")
        .query_async::<()>(&mut conn)
        .await
        .unwrap();
    let config = RedisCacheConfig {
        uri: config
            .uri
            .replacen("redis://", "redis://cache-test:fixture-password@", 1),
        max_size: 2,
    };
    let restricted_client = Client::open(config.uri.clone()).unwrap();
    let mut restricted_conn = connection(&restricted_client).await;
    let identity: String = redis::cmd("ACL")
        .arg("WHOAMI")
        .query_async(&mut restricted_conn)
        .await
        .unwrap();
    assert_eq!(
        identity, "cache-test",
        "fault injection must use the restricted user"
    );
    let restricted = cache::new_namespaced(&config, "app:prod").await.unwrap();

    let error = restricted.clear().await.expect_err("UNLINK is denied");

    assert!(matches!(error, CacheError::Redis(_)));
    assert_eq!(
        app.driver.get("key").await.unwrap().as_deref(),
        Some("keep")
    );
}

#[rstest]
#[case("")]
#[case(" \t\n")]
#[tokio::test]
async fn empty_namespace_is_rejected_before_connecting(#[case] namespace: &str) {
    let config = RedisCacheConfig {
        uri: "not a Redis URL".into(),
        max_size: 1,
    };
    let result = cache::new_namespaced(&config, namespace).await;
    let error = result.err().expect("invalid namespace");
    assert!(error.to_string().contains("namespace must not be empty"));
}

struct FixtureWorker(Arc<Notify>);

#[async_trait]
impl BackgroundWorker<String> for FixtureWorker {
    fn build(_ctx: &AppContext) -> Self {
        Self(Arc::new(Notify::new()))
    }

    async fn perform(&self, value: String) -> pipi::Result<()> {
        assert_eq!(value, "legacy payload");
        self.0.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn existing_queue_data_can_still_be_consumed() {
    let (_config, client, _container) = setup().await;
    queue::enqueue(
        &client,
        "FixtureWorker".into(),
        None,
        "legacy payload",
        None,
    )
    .await
    .unwrap();
    let mut conn = connection(&client).await;
    let id: String = conn.lindex("queue:default", 0).await.unwrap();
    assert!(queue::clear(&client).await.is_err());
    let completed = Arc::new(Notify::new());
    let mut registry = queue::JobRegistry::new();
    registry
        .register_worker("FixtureWorker".into(), FixtureWorker(completed.clone()))
        .unwrap();
    let token = CancellationToken::new();
    let handles = registry.run(
        &client,
        &queue::RunOpts {
            num_workers: 1,
            poll_interval_sec: 1,
            queues: None,
        },
        &token,
        &[],
    );
    let result = tokio::time::timeout(Duration::from_secs(5), completed.notified()).await;
    token.cancel();
    for handle in handles {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("worker shutdown")
            .unwrap();
    }
    result.expect("legacy job executed");
    let json: String = conn.get(format!("job:{id}")).await.unwrap();
    let job: queue::Job = serde_json::from_str(&json).unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.data, serde_json::json!("legacy payload"));
}
