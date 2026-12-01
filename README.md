<div align="center">

# Pipi

**Full-stack Rust web & application framework powered by Axum, SeaORM, and the Taozi stateful supervision microkernel.**

[![Crates.io (pipi-rs)](https://img.shields.io/crates/v/pipi-rs.svg?label=pipi-rs)](https://crates.io/crates/pipi-rs)
[![Crates.io (pipi-cli)](https://img.shields.io/crates/v/pipi-cli.svg?label=pipi-cli)](https://crates.io/crates/pipi-cli)
[![docs.rs](https://docs.rs/pipi-rs/badge.svg)](https://docs.rs/pipi-rs)
[![CI](https://github.com/sllt/pipi/actions/workflows/regression.yml/badge.svg)](https://github.com/sllt/pipi/actions/workflows/regression.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](https://github.com/sllt/pipi/blob/master/LICENSE)

English · [简体中文](https://github.com/sllt/pipi/blob/master/README-zh_CN.md)

</div>

---

Pipi pairs Rails-inspired full-stack productivity (scaffolding, migrations, auth, mailers, storage, caching, testing) with an OTP-style in-process supervision microkernel built on [Taozi](https://crates.io/crates/taozi). Stateless HTTP requests stay zero-hop fast on Axum, while stateful actors, daemons, background workers, CPU-heavy password hashing, persistent queues, and cron jobs run under deterministic supervision, bounded backpressure, and reverse-order graceful shutdown.

## Why Pipi?

- **Zero-Hop Stateless HTTP**: Standard CRUD and REST endpoints flow directly through `Axum Router -> Extractor -> Controller / SeaORM` with zero actor mailbox indirection.
- **Supervised Stateful Runtime (`Taozi` Microkernel)**: Every `AppContext` embeds an isolated `taozi::ActorSystem` and `PipiRootSupervisor` managing `Shared` (`Send`) and `Pinned` (`!Send`, thread-per-core) actors, supervised daemons (`Fatal` / `Restart` / `Degrade` with `wait_ready` readiness coupling), bounded `ComputeGate` (cancellation-safe Argon2 hashing), `AsyncJobPool`, persistent queue consumers, and overlap-safe Cron jobs.
- **Deterministic Lifecycle & Explicit Backpressure**: Unified startup rollback on failure, zero-I/O `/_readiness` fast-fail and `/_health` actor deadlock cycle detection, explicit HTTP backpressure mappings (`429 Overloaded`, `503 ServiceUnavailable`, `504 Timeout`), and strict 3-phase graceful shutdown (`Quiescing -> Draining -> TreeStopping`).
- **Full-Stack Batteries Included**: Interactive & non-interactive project generator (`pipi new`), code generators (`cargo pipi generate`), PostgreSQL & SQLite migrations and entities (`SeaORM`), persistent queues (`Postgres`, `SQLite`, `Redis`), hardened JWT / API-key / Magic-link authentication, multi-cloud storage (`OpenDAL`: local, memory, S3, GCS, Azure), namespaced caching (`Moka`, `Redis`), Tera + Fluent i18n views, and zero-leak multi-instance testing (`axum-test`).

## Runtime Architecture

Pipi keeps the stateless request path direct while organizing every stateful and background subsystem under a single root supervision tree (`"pipi"`):

```text
Incoming HTTP ──► Axum Router ──► Middlewares ──► Controllers / SeaORM (Zero-Hop Stateless Path)
                                                        │
                                                        ▼ ActorHandle<A> / ComputeGate / AsyncJobPool
AppContext.actors (taozi::ActorSystem)
└── PipiRootSupervisor ("pipi", Strategy::OneForOne)
    ├── 1. pipi/compute     (boots 1st, stops 5th)  Bounded Argon2 & blocking CPU gate
    ├── 2. pipi/async_jobs  (boots 2nd, stops 4th)  Bounded BackgroundAsync worker pool
    ├── 3. pipi/app         (boots 3rd, stops 3rd)  Shared & Pinned (!Send) actors + daemons
    ├── 4. pipi/queue       (boots 4th, stops 2nd)  Postgres / SQLite / Redis queue workers
    └── 5. pipi/cron        (boots 5th, stops 1st)  OverlapPolicy-guarded scheduled jobs
```

**Three-Phase Graceful Shutdown (`Quiescing -> Draining -> TreeStopping`)**:

1. **Quiescing**: `/_readiness` immediately switches to `503 Service Unavailable`, Cron and Queue pollers stop pulling new work, and the Axum HTTP server drains in-flight requests while downstream pools (`compute`, `async_jobs`, `app`) remain alive.
2. **Draining & TreeStopping**: `PipiRootSupervisor` stops children in strict reverse order (`cron -> queue -> app -> async_jobs -> compute`), waiting for each subtree to finish before stopping its dependencies.
3. **Teardown**: `Hooks::on_shutdown(&ctx)` executes, followed by `ActorSystem::shutdown` and DB/Redis pool cleanup.

## Quick Start

### Prerequisites

- **Rust 1.88+** (`edition = "2021"`)
- Optional: `sea-orm-cli` (`^1.1`) if you want `cargo pipi db entities` to regenerate SeaORM entities from your database schema

### 1. Install the CLI

```sh
cargo install pipi-cli
cargo install sea-orm-cli@^1.1 # Optional: needed for `cargo pipi db entities`
```

The crate name is `pipi-cli` and it installs the `pipi` binary.

### 2. Create a New Application

Run the interactive wizard or pass flags non-interactively:

```sh
# Interactive wizard (SaaS SSR, SaaS CSR, REST API, Lightweight, or Advanced)
pipi new

# Or generate non-interactively
pipi new -n myapp --db sqlite --bg async --assets none
cd myapp
```

Available generation flags:

| Flag | Values | Notes |
| --- | --- | --- |
| `-n, --name` | `<app_name>` | Project directory and crate name |
| `--db` | `sqlite`, `pg`, `none` | Database provider (SeaORM) |
| `--bg` | `async`, `queue`, `db-queue`, `blocking` | `async` (supervised actor pool), `queue` (Redis), `db-queue` (selected DB), `blocking` |
| `--assets` | `serverside`, `clientside`, `none` | Tera + Fluent SSR, SPA frontend, or API-only |

### 3. Run & Diagnose

```sh
cargo pipi start          # Start HTTP server
cargo pipi start --all    # Start HTTP server + queue worker + cron scheduler in one process
cargo pipi doctor         # Validate config, DB, and queue connectivity
cargo pipi routes         # List registered HTTP routes and methods
```

### Framework Dependency & Local Development

Generated applications depend on the `pipi-rs` framework crate under the `pipi` alias:

```toml
pipi = { package = "pipi-rs", version = "0.2.0" }
```

When developing the framework alongside a generated app, point `pipi new` to a local checkout:

```sh
PIPI_DEV_MODE_PATH=/absolute/path/to/pipi pipi new
```

## Stateless Routes + Supervised Actors in Practice

Generate a REST resource scaffold and a supervised actor with a couple of commands:

```sh
cargo pipi g scaffold posts title:string! content:text --api
cargo pipi g actor counter             # Tier A: Shared (Send) actor
cargo pipi g actor order_book --pinned # Tier B: Pinned (!Send) actor on dedicated shard
```

**1. Define a typed actor (`src/actors/counter.rs`)**:

```rust,ignore
use pipi::runtime::NamedActor;
use taozi::prelude::*;

#[derive(Actor, Default)]
pub struct CounterActor {
    counter: u64,
}

#[messages]
impl CounterActor {
    pub fn increment(&mut self, delta: u64) -> u64 {
        self.counter += delta;
        self.counter
    }

    pub fn get(&mut self) -> u64 {
        self.counter
    }
}

impl NamedActor for CounterActor {
    const PATH: &'static str = "pipi/app/counter";
}
```

**2. Register actors, daemons, or cron jobs in `Hooks::register_runtime` (`src/app.rs`)**:

```rust,ignore
use pipi::{app::AppContext, runtime::RuntimeRegistry, Result};

async fn register_runtime(reg: &mut RuntimeRegistry<'_>, _ctx: &AppContext) -> Result<()> {
    reg.spawn_service("counter", crate::actors::counter::CounterActor::default)
        .await?;
    Ok(())
}
```

**3. Extract `ActorHandle<A>` directly in Axum controllers (`src/controllers/counter.rs`)**:

```rust,ignore
use std::time::Duration;

use pipi::{prelude::*, runtime::ActorHandle};
use serde_json::json;

use crate::actors::counter::{CounterActor, Increment};

pub async fn bump(ActorHandle(counter): ActorHandle<CounterActor>) -> Result<Response> {
    let value = counter
        .call_timeout(Increment { delta: 1 }, Duration::from_secs(2))
        .await?;
    format::json(json!({ "value": value }))
}
```

Mailbox saturation, timeouts, or stopped actors automatically map to `429 Too Many Requests`, `504 Gateway Timeout`, or `503 Service Unavailable`.

## CLI & Code Generation Reference

Inside a Pipi application, `cargo pipi` dispatches commands across three tiers (pure local, config-only, and full `AppContext` with clean standalone teardown), so commands like `version`, `generate`, `doctor --config`, `scheduler`, and `db create` work without requiring an active database connection.

### Runtime & Diagnostics

| Command | Description |
| --- | --- |
| `cargo pipi start` | Start HTTP server (`--worker [tags]`, `--server-and-worker`, `--all`, `--binding`, `--port`) |
| `cargo pipi watch` | Watch files and restart server/worker during development (`--worker`, `--server-and-worker`) |
| `cargo pipi routes` | List all registered HTTP endpoints and chained methods |
| `cargo pipi middleware` | Inspect middleware stack (`--config` to display settings) |
| `cargo pipi doctor` | Verify environment & dependencies (`--config` prints redacted YAML, `--production` runs prod checks) |
| `cargo pipi version` | Print application version and build SHA |

### Database, Queues & Tasks

| Command | Description |
| --- | --- |
| `cargo pipi db <cmd>` | `create`, `migrate`, `down [N]`, `reset`, `status`, `entities`, `truncate`, `seed`, `schema` |
| `cargo pipi jobs <cmd>` | Manage persistent queues: `cancel`, `tidy`, `purge`, `dump`, `import` |
| `cargo pipi scheduler` | Run or inspect scheduled jobs (`--list`, `--name <job>`, `--tag <tag>`, `-c <file>`) |
| `cargo pipi task [name] [k:v...]` | List registered tasks or execute a one-off task with key-value parameters |

### Code Generators (`cargo pipi generate` / `cargo pipi g`)

| Generator | Description |
| --- | --- |
| `g scaffold <name> [fields...]` | Full CRUD model, migration, controller, and tests (`--api`, `--htmx`, `--html`) |
| `g controller <name> [actions...]` | Controller module and request tests (`--api`, `--htmx`, `--html`) |
| `g model <name> [fields...]` | SeaORM model, migration, and model test |
| `g migration <name> [fields...]` | Standalone database migration (`--without-tz` supported) |
| `g actor <name> [--pinned]` | Supervised Taozi `Shared` or `Pinned (!Send)` actor + unit test |
| `g worker <name>` | Background worker implementation and test |
| `g task <name>` | Custom CLI task and test |
| `g mailer <name>` | Mailer template and Rust wrapper |
| `g scheduler` | Scheduler YAML configuration template |
| `g data <name>` | Data loader module |
| `g deployment <docker\|nginx>` | Production `Dockerfile` / `.dockerignore` or Nginx config |
| `g override [path]` | Copy embedded generator templates locally for customization |

## Cargo Feature Flags & Workspace Layout

### `pipi-rs` Feature Flags

| Feature | Default | Description |
| --- | --- | --- |
| `with-db` | Yes | SeaORM + SQLx database layer (PostgreSQL & SQLite) and DB generators |
| `auth_jwt` | Yes | JWT signing/verification utilities and extractors |
| `cli` | Yes | `clap`-based application CLI (`pipi::cli`) |
| `cache_inmem` | Yes | In-memory cache driver backed by `moka` |
| `cache_redis` | No | Namespaced Redis cache driver (`bb8-redis`) |
| `bg_pg` / `bg_sqlt` / `bg_redis` | Yes | Persistent background job queues for PostgreSQL, SQLite, and Redis |
| `actor-observer` | Yes | Re-exports `taozi-observer` for runtime introspection |
| `actor-cluster` / `actor-etcd` / `actor-erlang` | No | Optional distributed Taozi actor extensions |
| `storage_aws_s3` / `storage_gcp` / `storage_azure` / `all_storage` | No | Cloud storage drivers via `opendal` |
| `embedded_assets` | No | Compile static assets into the application binary |
| `testing` | No | Request, DB, mailer, and queue testing utilities (`axum-test`, `tree-fs`) |

### Repository Workspace Crates

| Crate | Path | Purpose |
| --- | --- | --- |
| `pipi-rs` (lib `pipi`) | `./` | Core web framework and Taozi supervision microkernel |
| `pipi-gen` | `./pipi-gen` | Code and template generator library |
| `pipi-cli` (bin `pipi`) | `./pipi-new` | Standalone project scaffolding CLI and embedded starter templates |
| `xtask` | `./xtask` | Internal workspace release, version sync, and CI helper tasks |

## Testing, Contributing & License

- **Zero-Leak Multi-Instance Testing**: Under `Environment::Test`, Pipi configures each `AppContext`'s `ActorSystem` with `worker_count = 1` and `pinned_shards = 0` (no leaked OS threads across concurrent `#[tokio::test]` cases), and `pipi::testing::request` automatically shuts down the isolated context when each test finishes.
- **Release Notes**: See [CHANGELOG.md](https://github.com/sllt/pipi/blob/master/CHANGELOG.md).
- **Contributing**: Contributions are welcome — please read [CONTRIBUTING.md](https://github.com/sllt/pipi/blob/master/CONTRIBUTING.md).
- **License**: Licensed under the [Apache License, Version 2.0](https://github.com/sllt/pipi/blob/master/LICENSE).
