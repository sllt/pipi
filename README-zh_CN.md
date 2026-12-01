<div align="center">

# Pipi

**基于 Axum、SeaORM 与 Taozi 有状态监督微内核的 Rust 全栈 Web 与应用框架。**

[![Crates.io (pipi-rs)](https://img.shields.io/crates/v/pipi-rs.svg?label=pipi-rs)](https://crates.io/crates/pipi-rs)
[![Crates.io (pipi-cli)](https://img.shields.io/crates/v/pipi-cli.svg?label=pipi-cli)](https://crates.io/crates/pipi-cli)
[![docs.rs](https://docs.rs/pipi-rs/badge.svg)](https://docs.rs/pipi-rs)
[![CI](https://github.com/sllt/pipi/actions/workflows/regression.yml/badge.svg)](https://github.com/sllt/pipi/actions/workflows/regression.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

[English](./README.md) · 简体中文

</div>

---

Pipi 将类似 Rails 的全栈开发效率（脚手架、数据库迁移、认证、邮件、存储、缓存、测试工具）与基于 [Taozi](https://crates.io/crates/taozi) 的 OTP 风格进程内监督微内核融为一体。普通无状态 HTTP 请求继续沿 Axum 零跳转直通执行；有状态 Actor、常驻守护进程、后台任务、CPU 密集型密码哈希、持久化队列消费与定时调度则纳入统一监督树，具备有界背压、故障隔离以及严格逆序的优雅停机保证。

## 核心设计理念

- **无状态 HTTP 零跳转直通**：常规 CRUD 与 REST 接口直接走 `Axum Router -> Extractor -> Controller / SeaORM`，不为无状态请求强加任何 Actor 邮箱开销。
- **内置有状态监督微内核（Taozi）**：每个 `AppContext` 持有独立的 `taozi::ActorSystem` 与根监督器 `PipiRootSupervisor`，统一托管 `Shared`（`Send`）与 `Pinned`（`!Send` 绑核）Actor、常驻守护任务（支持 `Fatal` / `Restart` / `Degrade` 策略及 `wait_ready` 就绪联动）、有界 `ComputeGate`（可取消的 Argon2 异步哈希门控）、`AsyncJobPool`、持久队列消费者以及防重入 Cron 调度器。
- **确定性生命周期与显式背压**：多启动模式统一启动失败回滚；`/_readiness` 零 I/O 快速失败、`/_health` 集成 Actor 死锁环检测；过载与超时自动映射为语义化 HTTP 状态码（`429 Overloaded`、`503 ServiceUnavailable`、`504 Timeout`）；停机按 `Quiescing -> Draining -> TreeStopping` 三阶段严格逆序收尾。
- **开箱即用的全栈能力**：交互式与非交互式项目生成器（`pipi new`）、代码生成器（`cargo pipi generate`）、PostgreSQL / SQLite 迁移与实体生成（`SeaORM`）、持久化任务队列（`Postgres` / `SQLite` / `Redis`）、安全加固的 JWT / API Key / Magic Link 认证模板、多云存储（`OpenDAL`：本地 / 内存 / S3 / GCS / Azure）、带命名空间的缓存（`Moka` / `Redis`）、Tera + Fluent 多语言视图，以及零线程泄漏的多实例集成测试工具（`axum-test`）。

## 运行时架构

Pipi 保持无状态请求直通，同时将所有有状态与后台子系统组织在唯一的根监督树（`"pipi"`）下：

```text
HTTP 请求 ──► Axum Router ──► Middlewares ──► Controllers / SeaORM（无状态零跳转直通）
                                                      │
                                                      ▼ ActorHandle<A> / ComputeGate / AsyncJobPool
AppContext.actors (taozi::ActorSystem)
└── PipiRootSupervisor ("pipi", Strategy::OneForOne)
    ├── 1. pipi/compute     （第 1 启动 / 第 5 停机） 有界 Argon2 与 CPU 密集型算力门控
    ├── 2. pipi/async_jobs  （第 2 启动 / 第 4 停机） 有界 BackgroundAsync 异步任务池
    ├── 3. pipi/app         （第 3 启动 / 第 3 停机） 业务 Shared / Pinned (!Send) Actors 与 Daemons
    ├── 4. pipi/queue       （第 4 启动 / 第 2 停机） Postgres / SQLite / Redis 持久队列消费监督器
    └── 5. pipi/cron        （第 5 启动 / 第 1 停机） 支持 OverlapPolicy 防重入的定时任务监督器
```

**三阶段优雅停机（`Quiescing -> Draining -> TreeStopping`）**：

1. **Quiescing（静默排空）**：`/_readiness` 立即切为 `503 Service Unavailable`，Cron 与 Queue Poller 停止拉新，Axum HTTP 服务器排空在途请求（期间下游 `compute` / `async_jobs` / `app` 保持存活）。
2. **Draining & TreeStopping（严格逆序停树）**：`PipiRootSupervisor` 严格按 `cron -> queue -> app -> async_jobs -> compute` 逆序等待每棵子树彻底停稳后再停止其依赖层。
3. **资源回收**：执行 `Hooks::on_shutdown(&ctx)`，随后调用 `ActorSystem::shutdown` 并关闭数据库与 Redis 连接池。

## 快速开始

### 环境要求

- **Rust 1.88+**（`edition = "2021"`）
- 可选：`sea-orm-cli`（`^1.1`），仅在执行 `cargo pipi db entities` 从数据库反向生成实体代码时需要

### 1. 安装 CLI

```sh
cargo install pipi-cli
cargo install sea-orm-cli@^1.1 # 可选：仅执行 `cargo pipi db entities` 时需要
```

crates.io 上的包名为 `pipi-cli`，安装后的命令行工具为 `pipi`。

### 2. 创建新项目

可使用交互式向导或直接通过参数非交互生成：

```sh
# 交互式向导（可选 SaaS SSR、SaaS CSR、REST API、轻量服务或自定义高级配置）
pipi new

# 或直接非交互生成
pipi new -n myapp --db sqlite --bg async --assets none
cd myapp
```

常用生成参数：

| 参数 | 可选值 | 说明 |
| --- | --- | --- |
| `-n, --name` | `<app_name>` | 项目目录与 crate 名称 |
| `--db` | `sqlite`, `pg`, `none` | 数据库后端（SeaORM） |
| `--bg` | `async`, `queue`, `db-queue`, `blocking` | `async`（进程内受监督异步池）、`queue`（Redis）、`db-queue`（所选数据库队列）、`blocking` |
| `--assets` | `serverside`, `clientside`, `none` | Tera + Fluent 服务端渲染、前端 SPA 或纯 API |

### 3. 启动与诊断

```sh
cargo pipi start          # 启动 HTTP 服务
cargo pipi start --all    # 单进程同时启动 HTTP 服务、持久队列 Worker 与 Cron 调度器
cargo pipi doctor         # 校验配置、数据库与队列连通性
cargo pipi routes         # 查看已注册的 HTTP 路由与方法
```

### 框架依赖与本地联调

生成的新项目默认通过 `pipi` 别名依赖 `pipi-rs`：

```toml
pipi = { package = "pipi-rs", version = "0.2.0" }
```

在本地同时开发框架与示例应用时，可通过环境变量让新生成的项目直接指向本地源码目录：

```sh
PIPI_DEV_MODE_PATH=/absolute/path/to/pipi pipi new
```

## 无状态路由与有状态 Actor 协同示例

通过内置生成器快速创建 REST 脚手架与受监督 Actor：

```sh
cargo pipi g scaffold posts title:string! content:text --api
cargo pipi g actor counter             # Tier A：Shared (Send) Actor
cargo pipi g actor order_book --pinned # Tier B：Pinned (!Send) 绑核 Actor
```

**1. 定义强类型 Actor（`src/actors/counter.rs`）**：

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

**2. 在 `Hooks::register_runtime` 中注册 Actor、Daemon 或定时任务（`src/app.rs`）**：

```rust,ignore
use pipi::{app::AppContext, runtime::RuntimeRegistry, Result};

async fn register_runtime(reg: &mut RuntimeRegistry<'_>, _ctx: &AppContext) -> Result<()> {
    reg.spawn_service("counter", crate::actors::counter::CounterActor::default)
        .await?;
    Ok(())
}
```

**3. 在 Axum 控制器中直接提取 `ActorHandle<A>`（`src/controllers/counter.rs`）**：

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

当 Actor 邮箱背压饱和、调用超时或服务已停止时，框架会自动转换为 `429 Too Many Requests`、`504 Gateway Timeout` 或 `503 Service Unavailable`。

## CLI 与代码生成器速查

应用内的 `cargo pipi` 采用三层按需启动分发（纯本地、仅加载配置、完整 `AppContext` 并自动清理），因此 `version`、`generate`、`doctor --config`、`scheduler`、`db create` 等命令无需预先连上数据库即可运行。

### 运行与诊断

| 命令 | 说明 |
| --- | --- |
| `cargo pipi start` | 启动服务（支持 `--worker [tags]`、`--server-and-worker`、`--all`、`--binding`、`--port`） |
| `cargo pipi watch` | 开发期监听文件变更并自动重启（支持 `--worker`、`--server-and-worker`） |
| `cargo pipi routes` | 列出所有已注册的 HTTP 端点及多方法路由 |
| `cargo pipi middleware` | 查看中间件栈（`--config` 打印详细配置） |
| `cargo pipi doctor` | 检查环境与依赖连通性（`--config` 输出脱敏配置，`--production` 执行生产检查） |
| `cargo pipi version` | 显示应用版本与构建 SHA |

### 数据库、队列与任务

| 命令 | 说明 |
| --- | --- |
| `cargo pipi db <cmd>` | `create`、`migrate`、`down [N]`、`reset`、`status`、`entities`、`truncate`、`seed`、`schema` |
| `cargo pipi jobs <cmd>` | 持久队列运维：`cancel`、`tidy`、`purge`、`dump`、`import` |
| `cargo pipi scheduler` | 运行或查看定时任务（`--list`、`--name <job>`、`--tag <tag>`、`-c <file>`） |
| `cargo pipi task [name] [k:v...]` | 列出全部任务或按键值参数执行一次性 CLI 任务 |

### 代码生成器（`cargo pipi generate` / `cargo pipi g`）

| 生成器 | 说明 |
| --- | --- |
| `g scaffold <name> [fields...]` | 一次性生成完整 CRUD 模型、迁移、控制器与测试（`--api` / `--htmx` / `--html`） |
| `g controller <name> [actions...]` | 生成控制器模块与请求测试（`--api` / `--htmx` / `--html`） |
| `g model <name> [fields...]` | 生成 SeaORM 模型、迁移与模型测试 |
| `g migration <name> [fields...]` | 生成独立数据库迁移（支持 `--without-tz`） |
| `g actor <name> [--pinned]` | 生成受监督的 Taozi `Shared` 或 `Pinned (!Send)` Actor 及单元测试 |
| `g worker <name>` | 生成后台 Worker 与测试 |
| `g task <name>` | 生成自定义 CLI 任务与测试 |
| `g mailer <name>` | 生成邮件模板与 Rust 封装 |
| `g scheduler` | 生成调度器 YAML 配置模板 |
| `g data <name>` | 生成数据加载模块 |
| `g deployment <docker\|nginx>` | 生成生产环境 `Dockerfile` / `.dockerignore` 或 Nginx 配置 |
| `g override [path]` | 导出内置代码生成模板到本地以自定义覆写 |

## Cargo Feature 与仓库结构

### `pipi-rs` Feature 开关

| Feature | 默认开启 | 说明 |
| --- | --- | --- |
| `with-db` | 是 | SeaORM + SQLx 数据库层（PostgreSQL & SQLite）及数据库代码生成器 |
| `auth_jwt` | 是 | JWT 签发、验签工具与提取器 |
| `cli` | 是 | 基于 `clap` 的应用级 CLI（`pipi::cli`） |
| `cache_inmem` | 是 | 基于 `moka` 的进程内缓存驱动 |
| `cache_redis` | 否 | 支持显式命名空间隔离的 Redis 缓存驱动（`bb8-redis`） |
| `bg_pg` / `bg_sqlt` / `bg_redis` | 是 | PostgreSQL、SQLite 与 Redis 持久化后台任务队列 |
| `actor-observer` | 是 | 重导出 `taozi-observer` 运行时可观测性组件 |
| `actor-cluster` / `actor-etcd` / `actor-erlang` | 否 | 可选的 Taozi 分布式集群与互操作扩展 |
| `storage_aws_s3` / `storage_gcp` / `storage_azure` / `all_storage` | 否 | 基于 `opendal` 的云对象存储驱动 |
| `embedded_assets` | 否 | 将静态资源直接编译嵌入二进制 |
| `testing` | 否 | 请求、数据库、邮件与队列测试套件（`axum-test`、`tree-fs`） |

### 仓库 Crate 一览

| Crate | 目录 | 用途 |
| --- | --- | --- |
| `pipi-rs`（库名 `pipi`） | `./` | 核心 Web 框架与 Taozi 有状态监督微内核 |
| `pipi-gen` | `./pipi-gen` | 代码与模板生成库 |
| `pipi-cli`（命令 `pipi`） | `./pipi-new` | 独立项目脚手架 CLI 及内置 Starter 模板 |
| `xtask` | `./xtask` | 仓库内部版本同步、发布与 CI 辅助工具 |

## 测试、贡献与许可证

- **零泄漏多实例测试**：在 `Environment::Test` 下，Pipi 自动以 `worker_count = 1`、`pinned_shards = 0` 初始化每个 `AppContext` 的 `ActorSystem`，避免在并发 `#[tokio::test]` 中泄漏 OS 线程；`pipi::testing::request` 会在每个用例结束时自动完成上下文停机清理。
- **更新日志**：详见 [CHANGELOG.md](./CHANGELOG.md)。
- **参与贡献**：欢迎提交 Issue 与 PR，请参阅 [CONTRIBUTING.md](./CONTRIBUTING.md)。
- **开源协议**：本项目基于 [Apache License 2.0](./LICENSE) 开源。
