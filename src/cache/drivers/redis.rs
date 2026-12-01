//! # Redis Cache Driver
//!
//! This module implements a cache driver using Redis.
use std::time::Duration;

use async_trait::async_trait;
use bb8::Pool;
use bb8_redis::{
    bb8,
    redis::{cmd, AsyncCommands},
    RedisConnectionManager,
};

use super::CacheDriver;
use crate::cache::{CacheError, CacheResult};
use crate::config::RedisCacheConfig;

/// Creates a legacy Redis cache driver that preserves unprefixed keys.
///
/// Bulk clearing is refused because these keys have no ownership boundary.
/// Use [`new_namespaced`] for an explicitly scoped cache.
///
/// # Returns
///
/// A [`Cache`] instance.
///
/// # Errors
///
/// Returns a `CacheError` if there is an error connecting to Redis.
pub async fn new(config: &RedisCacheConfig) -> CacheResult<crate::cache::Cache> {
    Ok(crate::cache::Cache::new(Redis::from(
        create_pool(config).await?,
    )))
}

/// Creates a cache scoped to an explicit application/environment namespace.
///
/// Choose a stable, unique namespace such as `billing:production`. This is an
/// opt-in key format. The caller reserves the entire encoded prefix for this
/// cache; do not reuse a prefix containing unrelated data. Legacy keys outside
/// that prefix are neither read, migrated nor deleted. This is not a Redis ACL.
///
/// # Errors
///
/// Returns an error for an empty namespace or a failed Redis connection.
pub async fn new_namespaced(
    config: &RedisCacheConfig,
    namespace: &str,
) -> CacheResult<crate::cache::Cache> {
    let prefix = namespace_prefix(namespace)?;
    let pool = create_pool(config).await?;
    Ok(crate::cache::Cache::new(Box::new(Redis {
        pool,
        prefix: Some(prefix),
    })))
}

async fn create_pool(config: &RedisCacheConfig) -> CacheResult<Pool<RedisConnectionManager>> {
    let manager = RedisConnectionManager::new(config.uri.clone())?;
    Ok(Pool::builder()
        .max_size(config.max_size)
        .build(manager)
        .await?)
}

fn namespace_prefix(namespace: &str) -> CacheResult<String> {
    if namespace.trim().is_empty() {
        return Err(CacheError::Any(
            "Redis cache namespace must not be empty".into(),
        ));
    }
    // The byte length prevents namespaces containing ':' from overlapping.
    Ok(format!("pipi:cache:v1:{}:{namespace}:", namespace.len()))
}

fn prefix_pattern(prefix: &str) -> String {
    let mut pattern = String::new();
    for ch in prefix.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    pattern.push('*');
    pattern
}

/// Represents the Redis cache driver.
#[derive(Clone, Debug)]
pub struct Redis {
    pool: Pool<RedisConnectionManager>,
    prefix: Option<String>,
}

impl Redis {
    /// Constructs a legacy, unprefixed [`Redis`] instance from a connection pool.
    /// Its bulk clear operation is refused; use [`Self::from_namespaced`] for
    /// an explicitly scoped cache.
    ///
    /// # Returns
    ///
    /// A boxed [`CacheDriver`] instance.
    #[must_use]
    pub fn from(pool: Pool<RedisConnectionManager>) -> Box<dyn CacheDriver> {
        Box::new(Self { pool, prefix: None })
    }

    /// Constructs a namespaced driver using an existing connection pool.
    ///
    /// See [`new_namespaced`] for namespace and legacy-data semantics.
    ///
    /// # Errors
    ///
    /// Returns an error if the namespace is empty or whitespace only.
    pub fn from_namespaced(
        pool: Pool<RedisConnectionManager>,
        namespace: &str,
    ) -> CacheResult<Box<dyn CacheDriver>> {
        Ok(Box::new(Self {
            pool,
            prefix: Some(namespace_prefix(namespace)?),
        }))
    }

    fn key(&self, key: &str) -> String {
        self.prefix
            .as_ref()
            .map_or_else(|| key.to_owned(), |prefix| format!("{prefix}{key}"))
    }
}

#[async_trait]
impl CacheDriver for Redis {
    /// Sends a ping to Redis to check if it is reachable.
    ///
    /// # Errors
    ///
    /// Returns a `CacheError` if there is an error during the operation.
    async fn ping(&self) -> CacheResult<()> {
        let mut conn = self.pool.get().await?;
        match conn.ping::<Option<String>>().await? {
            Some(_) => Ok(()),
            None => Err(CacheError::Any("Redis ping failed".into())),
        }
    }

    /// Checks if a key exists in the cache.
    ///
    /// # Errors
    ///
    /// Returns a `CacheError` if there is an error during the operation.
    async fn contains_key(&self, key: &str) -> CacheResult<bool> {
        let mut connection = self.pool.get().await?;
        Ok(connection.exists(self.key(key)).await?)
    }

    /// Retrieves a value from the cache based on the provided key.
    ///
    /// # Errors
    ///
    /// Returns a `CacheError` if there is an error during the operation.
    async fn get(&self, key: &str) -> CacheResult<Option<String>> {
        let mut conn = self.pool.get().await?;
        let result: Option<String> = conn.get(self.key(key)).await?;
        Ok(result)
    }

    /// Inserts a key-value pair into the cache.
    ///
    /// # Errors
    ///
    /// Returns a `CacheError` if there is an error during the operation.
    async fn insert(&self, key: &str, value: &str) -> CacheResult<()> {
        let mut conn = self.pool.get().await?;
        conn.set::<_, _, ()>(self.key(key), value).await?;
        Ok(())
    }

    /// Inserts a key-value pair into the cache that expires after the specified
    /// number of seconds.
    ///
    /// # Errors
    ///
    /// Returns a [`super::CacheError`] if there is an error during the
    /// operation.
    async fn insert_with_expiry(
        &self,
        key: &str,
        value: &str,
        duration: Duration,
    ) -> CacheResult<()> {
        let mut conn = self.pool.get().await?;
        // Redis expects the expiry in seconds as a u64
        conn.set_ex::<_, _, ()>(self.key(key), value, duration.as_secs())
            .await?;
        Ok(())
    }

    /// Removes a key-value pair from the cache.
    ///
    /// # Errors
    ///
    /// Returns a `CacheError` if there is an error during the operation.
    async fn remove(&self, key: &str) -> CacheResult<()> {
        let mut conn = self.pool.get().await?;
        conn.del::<_, ()>(self.key(key)).await?;
        Ok(())
    }

    /// Clears this namespace using incremental SCAN and batched UNLINK.
    ///
    /// This is not an atomic snapshot: concurrent writes may or may not be
    /// removed. Quiesce writers first when a completely empty cache is needed.
    /// Errors can leave a partially cleared namespace; retrying is safe.
    ///
    /// # Errors
    ///
    /// Refuses legacy/unprefixed caches, without connecting or deleting anything.
    /// Also returns errors from Redis (UNLINK requires Redis 4 or later).
    async fn clear(&self) -> CacheResult<()> {
        let prefix = self.prefix.as_ref().ok_or_else(|| {
            CacheError::Any(
                "Redis cache clear refused: legacy keys have no ownership namespace; use \
                 new_namespaced or from_namespaced (legacy data is not migrated)"
                    .into(),
            )
        })?;
        let pattern = prefix_pattern(prefix);
        let mut conn = self.pool.get().await?;
        let mut cursor = 0_u64;
        const BATCH_SIZE: usize = 256;
        loop {
            // COUNT is a hint, not a hard limit. Bound each deletion separately.
            let (next, keys): (u64, Vec<Vec<u8>>) = cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(BATCH_SIZE)
                .query_async(&mut *conn)
                .await?;
            for batch in keys.chunks(BATCH_SIZE) {
                let owned: Vec<&[u8]> = batch
                    .iter()
                    .filter(|key| key.starts_with(prefix.as_bytes()))
                    .map(Vec::as_slice)
                    .collect();
                if !owned.is_empty() {
                    cmd("UNLINK")
                        .arg(owned)
                        .query_async::<usize>(&mut *conn)
                        .await?;
                }
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::tests_cfg::redis::setup_redis_container;
    use std::time::Duration;
    use testcontainers::{ContainerAsync, GenericImage};

    use super::*;

    async fn setup_redis_driver() -> (Box<dyn CacheDriver>, ContainerAsync<GenericImage>) {
        let (redis_url, container) = setup_redis_container().await;

        let redis_config = crate::config::RedisCacheConfig {
            uri: redis_url,
            max_size: 10,
        };

        let cache = new(&redis_config)
            .await
            .expect("Failed to create Redis driver");

        // Extract the driver from the Cache
        let driver = cache.driver;

        (driver, container)
    }

    #[tokio::test]
    async fn ping_returns_pong_when_redis_is_reachable() {
        let (redis, _container) = setup_redis_driver().await;

        assert!(redis.ping().await.is_ok());
    }

    #[tokio::test]
    async fn test_contains_key() {
        let (redis, _container) = setup_redis_driver().await;

        assert!(!redis
            .contains_key("test_key")
            .await
            .expect("Failed to check if key exists"));

        redis
            .insert("test_key", "test_value")
            .await
            .expect("Failed to insert key");

        assert!(redis
            .contains_key("test_key")
            .await
            .expect("Failed to check if key exists after insertion"));
    }

    #[tokio::test]
    async fn test_get_key_value() {
        let (redis, _container) = setup_redis_driver().await;

        redis
            .insert("test_key", "test_value")
            .await
            .expect("Failed to insert key");

        assert_eq!(
            redis
                .get("test_key")
                .await
                .expect("Failed to get value for key"),
            Some("test_value".to_string())
        );

        assert_eq!(
            redis
                .get("non_existent_key")
                .await
                .expect("Failed to get value for non-existent key"),
            None
        );
    }

    #[tokio::test]
    async fn test_remove_key() {
        let (redis, _container) = setup_redis_driver().await;

        redis
            .insert("test_key", "test_value")
            .await
            .expect("Failed to insert key");

        assert!(redis
            .contains_key("test_key")
            .await
            .expect("Failed to check if key exists"));

        redis
            .remove("test_key")
            .await
            .expect("Failed to remove key");

        assert!(!redis
            .contains_key("test_key")
            .await
            .expect("Failed to check if key exists after removal"));
    }

    #[tokio::test]
    async fn legacy_clear_is_refused() {
        let (redis, _container) = setup_redis_driver().await;

        let keys = vec!["key1", "key2", "key3"];
        for key in &keys {
            redis
                .insert(key, "test_value")
                .await
                .expect("Failed to insert key");
        }

        for key in &keys {
            assert!(redis
                .contains_key(key)
                .await
                .expect("Failed to check if key exists"));
        }

        let error = redis
            .clear()
            .await
            .expect_err("legacy clear must be refused");
        assert!(error.to_string().contains("no ownership namespace"));

        for key in &keys {
            assert!(redis
                .contains_key(key)
                .await
                .expect("Failed to check if key exists after clear"));
        }
    }

    #[tokio::test]
    async fn test_expiry() {
        let (redis, _container) = setup_redis_driver().await;

        redis
            .insert_with_expiry("expiring_key", "test_value", Duration::from_secs(1))
            .await
            .expect("Failed to insert key with expiry");

        assert!(redis
            .contains_key("expiring_key")
            .await
            .expect("Failed to check if key exists"));

        tokio::time::sleep(Duration::from_secs(2)).await;

        assert!(!redis
            .contains_key("expiring_key")
            .await
            .expect("Failed to check if key exists after expiry"));
    }
}
