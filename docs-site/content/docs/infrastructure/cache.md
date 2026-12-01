+++
title = "Cache"
description = ""
date = 2024-02-07T08:00:00+00:00
updated = 2025-04-22T08:00:00+00:00
draft = false
weight = 2
sort_by = "weight"
template = "docs/page.html"

[extra]
lead = ""
toc = true
top = false
flair =[]
+++

`Pipi` provides a cache layer to improve application performance by storing frequently accessed data.

## Supported Cache Drivers

Pipi supports several cache drivers out of the box:

1. **Null Cache**: A no-op cache that doesn't actually store anything (default)
2. **In-Memory Cache**: A local in-memory cache using the `moka` crate
3. **Redis Cache**: A distributed cache using Redis

## Default Behavior

By default, `Pipi` initializes a `Null` cache driver. The Null driver implements the cache interface but doesn't actually store any data:

- `get()` operations always return `None`
- Other operations like `insert()`, `remove()`, etc. return errors with a message indicating the operation is not supported

If you use the cache functionality without configuring a proper cache driver, many operations will result in errors. It's recommended to configure a real cache driver for production use.

## Configuring Cache Drivers

You can configure your preferred cache driver in your application's configuration files (e.g., `config/development.yaml`).

### Configuration Examples

#### Null Cache (Default)

```yaml
cache:
  kind: Null
```

#### In-Memory Cache
feature `cache_inmem` enable by default
```yaml
cache:
  kind: InMem
  max_capacity: 33554432 # 32MiB (default if not specified)
```

#### Redis Cache
feature `cache_redis` should be enabled
```yaml
cache:
  kind: Redis
  uri: "redis://localhost:6379"
  max_size: 10 # Maximum number of connections in the pool
```

If no cache configuration is provided, the `Null` cache will be used by default.

### Redis namespaces and clearing (next patch, unreleased)

The YAML configuration above retains the old, **unprefixed** key format for
compatibility. Its `clear()` now returns an error without deleting data: raw
keys cannot distinguish cache data from jobs or another application. Existing
`get`, `insert`, `contains_key`, expiry and exact-key `remove` behavior is unchanged.

To opt into scoped keys, replace the cache in your application's existing
`Hooks::after_context` implementation (merge this with any existing hook logic):

```rust
async fn after_context(mut ctx: pipi::app::AppContext) -> pipi::Result<pipi::app::AppContext> {
    if let pipi::config::CacheConfig::Redis(config) = &ctx.config.cache {
        let namespace = format!("{}:{}", Self::app_name(), ctx.environment);
        let cache = pipi::cache::drivers::redis::new_namespaced(config, &namespace).await?;
        ctx.cache = std::sync::Arc::new(cache);
    }
    Ok(ctx)
}
```

Keep `cache_redis` enabled. Use a stable application identifier unique to the
deployment, plus the environment; override the example namespace if two
independent applications use the same `app_name()`. The namespace must not be
empty. Existing custom connection pools can use
`Redis::from_namespaced(pool, namespace)` instead.

The encoded key is `pipi:cache:v1:<namespace byte length>:<namespace>:<logical key>`.
Length framing separates nested names, and glob characters in namespaces are
treated literally when clearing. Selecting a namespace explicitly reserves that
whole encoded prefix: choose an unused prefix, or one already owned by this
cache. Namespaces are not access-control boundaries against other Redis clients.

Scoped clearing uses [SCAN](https://redis.io/docs/latest/commands/scan/) and
[UNLINK](https://redis.io/docs/latest/commands/unlink/) (Redis 4+), not `FLUSHDB`
or `KEYS`. Deletion batches are capped at 256 keys; SCAN's COUNT is only a hint,
not a hard reply-size limit. Clearing is **not atomic**: concurrent writes may
or may not survive. Stop writers first if an empty namespace is required.
Failures can leave partial progress and are returned to the caller, not hidden;
retry after correcting the failure. This driver does not implement a
Redis Cluster-wide scan.

There is no automatic legacy read fallback or migration. Prefer rebuilding
disposable caches in a fresh namespace; retain old data until the rollback
window ends. For data that cannot be regenerated, stop writers, verify exact
key ownership, copy values with their remaining TTLs, validate, then switch all
instances together. If ownership is ambiguous, stop rather than infer it from
key names. Rollback requires stopping scoped writers and switching readers back;
the untouched legacy cache may be stale and must be invalidated explicitly if
needed. Do not downgrade to an old implementation just to restore `FLUSHDB`.

## Using the Cache

All items are cached as serialized values with string keys.

```rust
use std::time::Duration;
use pipi::cache;
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize)]
struct User {
    name: String,
    age: u32,
}

async fn test_cache(ctx: AppContext) -> Result<()> {
    // Insert a simple string value
    ctx.cache.insert("string_key", "simple value").await?;

    // Insert a structured value
    let user = User { name: "Alice".to_string(), age: 30 };
    ctx.cache.insert("user:1", &user).await?;

    // Insert with expiration
    ctx.cache.insert_with_expiry("expiring_key", "temporary value", Duration::from_secs(300)).await?;

    // Retrieve a string value
    let string_value = ctx.cache.get::<String>("string_key").await?;

    // Retrieve a structured value
    let user = ctx.cache.get::<User>("user:1").await?;

    // Remove a value
    ctx.cache.remove("string_key").await?;

    // Check if a key exists
    let exists = ctx.cache.contains_key("user:1").await?;

    // Get or insert (retrieve if exists, otherwise compute and store)
    let lazy_value = ctx.cache.get_or_insert::<String, _>("lazy_key", async {
        Ok("computed value".to_string())
    }).await?;

    Ok(())
}
```

See the [Cache API](https://docs.rs/pipi-rs/latest/pipi/cache/struct.Cache.html) docs for more examples.
