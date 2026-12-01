# Pipi 架构审查与开发方案（2026-11-30）

> 本文档取代旧版 2026 年 9 月路线图与待办清单，完全基于 **2026-11-30 当前仓库真实代码**（已完成 `taozi 0.1.0` 微内核集成）重新逐模块审查后编写。配套微内核设计细则见同目录 [pipi-taozi-kernel-design-2026-11-30.md](./pipi-taozi-kernel-design-2026-11-30.md)。

---

## 1. 当前代码基线（2026-11-30）

### 1.1 定位与双 Workspace 组成

Pipi 当前定位为 **Axum 0.8 + SeaORM 1.1 + Taozi 0.1 有状态监督微内核** 的 Rust 全栈/后端应用框架。仓库包含 **2 个独立的 Cargo Workspace**（需注意：根目录 `cargo --workspace` 不会覆盖 `pipi-new/`）：

| 所属 Workspace | Crate | 路径 | 当前版本 | 职责 |
| :--- | :--- | :--- | :--- | :--- |
| 根 Workspace（`Cargo.toml:1-3`） | `pipi-rs` | `Cargo.toml` | `0.1.1`（目标 `0.2.0`） | 核心 Web 框架、数据库、队列、缓存、存储、邮件及 `taozi` 监督运行时微内核（`edition = "2021"`, `rust-version = "1.88"`） |
| 根 Workspace（`Cargo.toml:2`） | `pipi-gen` | `pipi-gen/Cargo.toml` | `0.1.1`（目标 `0.2.0`） | 代码生成器（`model` / `migration` / `scaffold` / `controller` / `task` / `scheduler` / `worker` / `mailer` / `data` / `deployment`） |
| 根 Workspace（`Cargo.toml:2`） | `xtask` | `xtask/Cargo.toml` | 内部工具 | 版本号同步与发布辅助任务 |
| 独立 Workspace（`pipi-new/Cargo.toml:1`） | `pipi-cli` | `pipi-new/Cargo.toml` | `0.1.1`（目标 `0.2.0`） | 交互式项目脚手架工具（`pipi new`）、`setup.rhai` 与基础工程模板 `pipi-new/base_template/` |

> 注：根 `Cargo.toml:3` 目前仍保留过期配置 `exclude = ["starters"]`，在 `M1-8` 中一并修正为 `exclude = ["pipi-new"]`。

### 1.2 当前工作区已完成并验证的能力（不再列入待办）

1. **Taozi `0.1.0` 有状态监督微内核集成**（`src/runtime/{mod,extractor,compute,async_jobs,daemon,queue,cron}.rs`、`tests/taozi_kernel.rs` 24/24 用例通过）：
   - **根监督树与双句柄注入**：每个 `AppContext` 内置 `actors: taozi::ActorSystem` 与 `runtime: Arc<RuntimeKernel>`（`src/app.rs:255-277`、`src/boot.rs:349-389`），根监督者 `PipiRootSupervisor` 按 `compute -> async_jobs -> app -> queue -> cron` 启动、按严格逆序停机。
   - **用户扩展点 `Hooks::register_runtime(&mut RuntimeRegistry<'_>, &AppContext)`**（`src/app.rs:463-468`）：`RuntimeRegistry` 提供 `spawn_actor`、`spawn_service`、`spawn_pinned_actor`（含 `Ref` 发布就绪等待）、`spawn_sharded_actor`、`add_daemon`（`Fatal` / `Restart` / `Degrade` 策略 + `wait_ready` + `required` 就绪联动）与 `add_cron`（进程内类型化 Cron）。
   - **Axum 提取器与背压状态映射**：`ActorHandle<A>` 与 `NamedActor`（`src/runtime/extractor.rs:16-74`），以及 `Error::Overloaded` (`429`)、`Error::Timeout` (`504`)、`Error::ServiceUnavailable` (`503`)（`src/errors.rs:113-121`、`src/controller/mod.rs:233-244`）。
   - **有界 CPU 计算闸门 `ComputeGate`**（`src/runtime/compute.rs`）：提供取消安全的 `hash::hash_password_async(&ctx, pass)` 与 `hash::verify_password_async(&ctx, pass, hash)`（`src/hash.rs:69-88`，底层委托 `ctx.runtime.compute()`），避免 Argon2 占满 Tokio 工作线程。
   - **有界内存异步作业池 `AsyncJobPool`**（`src/runtime/async_jobs.rs`）：以 `OneForOne` + `PreserveRef` 接管 `WorkerMode::BackgroundAsync`（`src/bgworker/mod.rs:670-677`），新增 `BackgroundWorker::perform_later_wait`（`src/bgworker/mod.rs:684-706`）。
   - **基于 Actor 的 Cron 调度器 `CronSupervisorActor`**（`src/runtime/cron.rs`、`src/scheduler.rs`）：移除 `tokio-cron-scheduler` 与 `duct_sh`，支持 `OverlapPolicy` 与 `kill_on_drop(true)` 异步子进程，保留全部既有快照测试与英文频率表达式解析。
   - **统一启动回滚与三阶段优雅停机（`Quiescing -> Draining -> TreeStopping`）**：覆盖所有 `StartMode`（`src/boot.rs:86-166, 433-456`）；`Hooks::serve` 在 `http_drain_timeout` 排空在途 HTTP 请求后再执行 `Hooks::on_shutdown`（`src/app.rs:339-389`）。
   - **快返就绪探针与死锁检测**：`/_readiness` 在 `!ctx.runtime.is_ready()`（`Quiescing` 或必需 Daemon 未就绪/退避中）时零 I/O 立即返回 `503`，就绪后继续校验 DB / Queue / Cache `ping()`（`src/controller/monitoring.rs:71-135`）；`/_health` 在 `runtime.deadlock_check` 启用时集成 `ctx.actors.detect_deadlock_cycles()`（`src/controller/monitoring.rs:32-63`）。
   - **可选分布式与观测特性**：默认启用 `actor-observer`（`taozi-observer = "0.1.0"`），可选暴露 `actor-cluster` / `actor-etcd` / `actor-erlang`。
2. **工作区已落地的核心边界修复**：
   - MSRV 明确为 `rust-version = "1.88"`（`Cargo.toml:7`）。
   - `Error::WithBacktrace` 递归解包保留内层 HTTP 状态码（`src/controller/mod.rs:184-190`、`tests/error_responses.rs`）。
   - `WorkerMode::BackgroundQueue` 缺少队列提供者时显式报错 `Error::QueueProviderMissing`（`src/bgworker/mod.rs:138, 656-660`、`tests/queue_submission.rs`）。
   - 拒绝无命名空间旧版 Redis 队列的 `FLUSHDB` 与全库清理（`src/bgworker/redis.rs:150-169, 553-570`、`tests/redis_clear_boundaries.rs`），并为 Redis 缓存提供 `Redis::new_namespaced`（`src/cache/drivers/redis.rs`）。

> 注：上述变更目前均在本地 `master` 工作区中尚未提交，已完成远端 Rust 1.95.0 全量回归测试。

---

## 2. 当前代码深度 Review 问题清单

以下问题全部经由当前源码逐行核实，按严重级别划分：

- **`[P0]`**：直接阻塞 `v0.2.0` 发布的安全漏洞、默认脚手架损坏、CLI 死锁/资源泄漏或发版工具断裂。
- **`[P1]`**：生产可靠性、敏感信息脱敏、开发体验与代码整洁度缺陷。
- **`[P2]`**：中长期框架竞争力与架构演进缺口。

### 2.1 CLI 生命周期与数据库工具缺陷（`src/cli.rs`、`src/db.rs`）

1. **`[P0]` `cli::main` 无条件提前构建 `AppContext` 且存在二次初始化与线程泄漏**（`src/cli.rs:706-853`, `856-989`, `1219`）
   - `#[cfg(feature = "with-db")]`（`710-711` 行）与 `#[cfg(not(feature = "with-db"))]`（`860-861` 行）两套 `cli::main` 都在匹配 `cli.command` **之前**无条件调用 `create_context::<H>(&environment, config).await?`，提前连上数据库、队列、缓存并启动整套 `taozi::ActorSystem` + `PipiRootSupervisor`。
   - **后果 1（二次启动与资源泄漏）**：在 `with-db` 分支下，`Start`（`741` 调用 `create_app`）、`Jobs`（`759` -> `1219`）、`Routes`（`762`）、`Middleware`（`766`）、`Task`（`786`）与 `Scheduler`（`795`）全部**第二次**调用 `create_context::<H>`（`not(with-db)` 分支下的 `Start` `890` 与 `Jobs` `925` -> `1219` 同样二次调用），导致第一份 `AppContext` 的连接池与 `ActorSystem` 线程未停机直接泄漏，且 `H::after_context` 被重复执行两次；非 `Start` 命令退出时也未调用 `ctx.runtime.shutdown_standalone(&ctx).await`。
   - **后果 2（离线命令与建库死锁）**：`cargo pipi version`（`822`）、`watch`（`826`）、`generate`（`800`）、`doctor --config`（`807`）以及 **`db create`**（`751`）都会在数据库尚未创建或 Redis/DB 离线时直接报错退出——`db create` 陷入“必须先连上目标库才能创建目标库”的逻辑死锁。
2. **`[P0]` `db::create` Postgres URI 替换损坏且拒绝 `postgresql://`**（`src/db.rs:210-224`, `724-757`）
   - `211` 行仅判断 `starts_with("postgres://")`，拒绝标准 `postgresql://` 连接串。
   - `220` 行使用 `db_uri.replace(db_name, "/postgres")`：由于 `extract_db_name` 返回的 `db_name` 不带前导 `/`，替换必然产生双斜杠 `//postgres`；更严重的是，当用户名、密码或主机名包含与库名相同的子串（如 `postgres://pipi:pipi@localhost:5432/pipi`）时，会直接破坏认证凭据变成 `postgres:///postgres:/postgres@localhost:5432//postgres`。同时 `create_postgres_database`（`src/db.rs:748`）直接拼接未校验/未转义的 `CREATE DATABASE {db_name}`。

### 2.2 `pipi-new` 脚手架模板安全、配置与 CI 缺陷（`pipi-new/`）

3. **`[P0]` 默认认证模板存在多项安全漏洞、测试缺陷与阻塞 Tokio 线程问题**（`pipi-new/base_template/src/controllers/auth.rs`、`src/models/users.rs`、`src/tasks/user_create.rs`、`tests/requests/{auth,prepare_data}.rs.t`、`tests/models/users.rs.t`）
   - **邮箱验证形同虚设**：`auth.rs:74-75` 注释声明未验证邮箱不可登录，但 `login`（`auth.rs:137-159`）完全未校验 `user.email_verified_at.is_some()`，新注册用户无需验证邮箱即可直接换取有效 JWT（且 `tests/requests/prepare_data.rs.t:29-33` 错发 `POST /api/auth/verify` 404 请求却一直被该漏洞掩盖）。
   - **验证 Token 与重置密码 Token 永不过期且不清理**：`users.rs:275, 293` 虽然记录了 `email_verification_sent_at` 和 `reset_sent_at`，但 `find_by_verification_token`（`users.rs:95-108`）和 `find_by_reset_token`（`users.rs:151-161`）均未检查过期时间；`ActiveModel::verified`（`users.rs:307-310`）也未将 `email_verification_token` 清空为 `None`。
   - **一次性 Token 存在 TOCTOU 并发重放窗口**：`reset`（`auth.rs:120-133`）与 `magic_link_verify`（`auth.rs:208-227`）均采用先 `SELECT` 后无条件 `UPDATE` 的两步操作，并发请求可多次消费同一个一次性 Token。
   - **Magic Link 硬编码邮箱域名白名单**：`auth.rs:16-20, 185-192` 硬编码 `@example\.com$|@gmail\.com$`，新建项目默认拒绝所有其他真实邮箱域名。
   - **缺少密码长度校验**：`users.rs:26-41` 仅校验 `name` 与 `email`，允许空密码 `""` 注册/重置，且未限制超大密码输入（Argon2 DoS 风险）。
   - **仍使用同步 Argon2 阻塞 Tokio 线程**：`users.rs:205, 234, 327` 直接调用同步 `hash::verify_password` / `hash::hash_password`，绕过了框架刚落地的 `ComputeGate`（`hash::hash_password_async(&ctx, ...)` / `hash::verify_password_async(&ctx, ...)` 或 `ctx.runtime.compute()`）。
4. **`[P0]` 生产配置为空文件 & 开发/测试默认连接池配置不合理**（`pipi-new/base_template/config/`、`pipi-new/setup.rhai:49`）
   - `pipi-new/base_template/config/production.yaml` 为 **0 字节空文件**（`setup.rhai:49` 通过 `gen.copy_file("config/production.yaml")` 原样复制），新项目在 `PIPI_ENV=production` 下必然反序列化失败崩溃。
   - `development.yaml.t:110-116` 与 `test.yaml.t:107-113` 默认设置 `max_connections: 1`、`connect_timeout: 500`（500ms）、`idle_timeout: 500`（500ms）：连接池上限为 1 在并发请求或事务内（如 `users.rs:218`）叠加查询时极易超时死锁，且 500ms `idle_timeout` 会导致频繁断连重建。
   - 模板配置尚未体现新增的 `runtime:` 配置段文档注释。
5. **`[P0]` 生成项目的 GitHub Actions CI 工作流不可用**（`pipi-new/base_template/.github/workflows/ci.yaml.t`）
   - 使用已归档停维的 `actions-rs/cargo@v1`（`29, 50, 107` 行）。
   - Client 模板第 `98` 行引用了未定义的 `${{matrix.node-version}}`，导致 CI YAML 无法解析运行。
   - 无条件拉起 Postgres/Redis 服务并硬编码 Postgres `DATABASE_URL`（`62-85, 112-113` 行），未按用户向导选择的 DB / Queue 选项裁剪。
6. **`[P0]` 发版版本同步脚本 `xtask` 失修**（`xtask/src/bump_version.rs:45-80`、`pipi-new/src/lib.rs:12`）
   - 未同步更新 `pipi-new/Cargo.toml` 与 `pipi-new/src/lib.rs:12` 的 `pub const PIPI_VERSION: &str = "0.1.1"`，且仍引用早已删除的 `starters/` 目录。

### 2.3 日志脱敏、配置展示与路由自省缺陷（`src/controller/`、`src/config.rs`）

7. **`[P1]` HTTP 请求日志记录完整原始 URI 存在敏感凭据泄漏**（`src/controller/middleware/logger.rs:91`）
   - 直接打印 `uri = %request.uri()`，会把查询串中的 `?token=...&code=...` 以及 `/api/auth/verify/{token}`、`/api/auth/magic-link/{token}` 等路径凭据原样写入日志系统。
8. **`[P1]` `Config::Display` 明文输出全部密钥**（`src/config.rs:791`、`src/cli.rs:807`）
   - `cargo pipi doctor --config` 直接打印未脱敏的 `Config`，泄露 `auth.jwt.secret`、数据库 URI 密码、Redis URI 密码与 SMTP 密码。
9. **`[P1]` 路由方法自省存在冗余调用且丢失多方法链式路由**（`src/controller/routes.rs:82-86`、`src/controller/describe.rs:19-42`）
   - `routes.rs:82` 无意义调用 `describe::method_action(&method);` 并丢弃返回值，`85` 行又调用一次。
   - `describe.rs:30` 对 `format!("{method:?}")` 使用单次 `.captures(...)` 而非 `.captures_iter(...)`，当同一 `MethodRouter` 链式绑定多个动词（如 `get(list).post(add)`）时，`cargo pipi routes` 只输出第一个动词，丢失其余所有方法。

### 2.4 持久化队列后端可靠性缺陷（`src/bgworker/{pg,sqlt,redis}.rs`）

10. **`[P1]` 未知任务类名导致 Job 永久卡死在 `processing`**（`src/bgworker/pg.rs:177-182`、`sqlt.rs:176-181`、`redis.rs:206-214`）
    - 任务出队后若 `worker_handlers.get(&job.name)` 为 `None`，三个后端均只打印 `error!` 日志，不调用 `fail_job` 也不移出 `processing`，导致作业永久僵尸化。
11. **`[P1]` SQL 队列表缺少主键与出队复合索引**（`src/bgworker/pg.rs:234-245`、`sqlt.rs:232-243`）
    - `pg_pipi_queue` 与 `sqlt_pipi_queue` 的 `id` 列未建 `PRIMARY KEY`，且无 `(status, run_at)` 索引，高积压下每次轮询退化为全表扫描。
12. **`[P1]` `fail_job` 覆盖或污染原始业务参数**（`src/bgworker/redis.rs:434-435`、`pg.rs:391`、`sqlt.rs:442`）
    - Redis 后端在失败时直接 `job.data = json!({ "error": ... })`，**彻底覆盖销毁原始任务入参**，导致失败任务无法排障或重试。
    - PG / SQLite 后端把 `{"error": ...}` 合并写回 `task_data`，若 Worker 参数结构体带 `#[serde(deny_unknown_fields)]`，`requeue` 重试必然反序列化失败。
13. **`[P1]` Redis 队列不支持延迟调度 `run_at` 且管理操作使用阻塞式 `KEYS`**（`src/bgworker/redis.rs:276-301, 476, 483, 588`）
    - 入队直接 `RPUSH` 到立即可消费队列，忽略未来执行时间；`get_jobs` / `requeue` 使用 `KEYS queue:*` / `KEYS processing:*`，在生产 Redis 上存在阻塞风险。
14. **`[P2]` 缺少租约续期（Lease/Heartbeat）、自动退避重试、DLQ 与事务发件箱（Outbox）**。

### 2.5 Taozi 开发者体验、遗留告警与平台能力缺口

15. **`[P1]` Taozi 微内核在 CLI 生成器与项目模板中的入口不足**（`pipi-gen/`、`pipi-new/`）
    - 尚无 `cargo pipi generate actor <name>` 代码生成器；`pipi-new/base_template/src/app.rs.t` 未展示 `Hooks::register_runtime` 引导模板；`base_template` 默认不存在 `src/actors/mod.rs`（生成器需参考 `templates/data/0_mod.t` 自动初始化模块声明）。
    - `pipi-new/src/wizard.rs:89` 与 `pipi-new/src/settings.rs:66-68` 选择 `BackgroundQueue` 时硬编码绑定 Redis，即便用户已选用 Postgres 或 SQLite 也无法直接复用数据库队列。
16. **`[P1]` 根 Workspace 存在 6 处遗留 Clippy / 编译器告警**（Rust 1.95.0）：
    - `src/bgworker/redis.rs:351`（`unnecessary_map_or`）
    - `src/schema.rs:580`（`collapsible_match`）
    - `src/controller/views/engine.rs:21`（`type_complexity`）
    - `src/storage/stream.rs:27`（`io_other_error`）
    - `pipi-gen/src/lib.rs:409`（`manual_inspect`）
    - `src/controller/middleware/catch_panic.rs:77`（never-type fallback future-incompat 告警）
17. **`[P2]` 高层平台能力缺口**：
    - 尚无类型化 HTTP Handler 契约、统一验证提取器与 OpenAPI 3.0.3 自动生成（`pipi-gen/src/templates/scaffold/api/controller.t` 无参数校验与分页）。
    - 尚未将 `taozi` 优势延伸至 WebSocket / SSE 实时有状态网关与 `taozi-observer` 可视化/指标诊断端点。
    - `users.api_key` 明文存储（`pipi-new/base_template/src/models/users.rs:53`），缺少内置限流中间件与 Refresh Token / 吊销机制。

---

## 3. 分阶段开发路线图（`v0.2.0` -> `v0.5.0`）

```mermaid
flowchart LR
    M1["Milestone 1: v0.2.0\n微内核正式版 + CLI/脚手架 P0 加固"] --> M2["Milestone 2: v0.3.0\n类型安全 HTTP 契约 + OpenAPI 3.0.3"]
    M2 --> M3["Milestone 3: v0.4.0\n生产级队列引擎 (Lease/Retry/Outbox)"]
    M3 --> M4["Milestone 4: v0.5.0\n实时 WS/SSE Actor 网关 + Observer 运维"]
```

---

### Milestone 1：`v0.2.0` —— Taozi 微内核正式发布与脚手架/CLI 安全收口（当前优先，预计 2~3 天）

**目标**：将已完成验证的 `taozi 0.1.0` 微内核与全部 `[P0]`、低风险高收益 `[P1]` 问题一次收口，对外发布干净、安全、开箱即用的 `v0.2.0`。

| 任务 ID | 任务名称 | 涉及文件 | 具体改动与验收标准 |
| :--- | :--- | :--- | :--- |
| **M1-1** | CLI 按需初始化、单次构建与 `db::create` 修复 | `src/cli.rs`, `src/boot.rs`, `src/db.rs` | 1. 将 `with-db` 与 `not(with-db)` 两套 `cli::main` 统一为三层按需分发：<br>&nbsp;&nbsp;- **纯本地层**（不读配置不建 Context）：`Version`、`Watch`<br>&nbsp;&nbsp;- **仅配置层**（仅执行 `H::load_config` + `logger::init::<H>(&config.logger)?`，因 `H::init_logger` 依赖 `&AppContext`）：`Generate`、`Doctor --config`、`Db::Create`、`Task`（无 `name` 仅列出任务）、以及 `Scheduler`（`boot::scheduler` 仅读取 `environment` + `config.scheduler`，`Scheduler::run` 内部自带独立 `ActorSystem`；为 `boot.rs` 增加基于配置的内部分发辅助函数同时保持公开 `run_scheduler` 签名兼容）<br>&nbsp;&nbsp;- **单次运行时层**：`Start` 直接只调一次 `create_app`；`Task`（带 `name`）/`Jobs`/`Db`(其余)/`Routes`/`Middleware`/`Doctor` 仅调用一次 `create_context` 并走 `H::init_logger`，命令结束前统一执行 **`ctx.runtime.shutdown_standalone(&ctx).await`** 回收 `ActorSystem`。<br>2. 修复 `db::create`（`src/db.rs:210-224`）与 `create_postgres_database`（`src/db.rs:724-757`）：同时支持 `postgres://` 与 `postgresql://`，仅替换 URL path 中的目标库名为 `/postgres`，对库名做标识符校验与双引号转义；补充同名 user/db 与 `postgresql://` 单元测试。 |
| **M1-2** | 脚手架认证模板安全加固、`ComputeGate` 接入与测试同步 | `pipi-new/base_template/src/controllers/auth.rs`, `src/models/users.rs`, `src/tasks/user_create.rs`, `tests/requests/auth.rs.t`, `tests/requests/prepare_data.rs.t`, `tests/models/users.rs.t`, `tests/{requests,models}/snapshots/*` | 1. `login` 检查 `user.email_verified_at.is_some()`（与 `verify` 文档契约一致）。<br>2. `verified` 清空 `email_verification_token = Set(None)`；为邮箱验证 Token（24h）与重置密码 Token（30m）补充过期校验。<br>3. `magic_link_verify` 与 `reset` 改为条件原子 `UPDATE ... WHERE token = $1` 并校验 `rows_affected == 1`，消除并发重放。<br>4. 移除 `@example.com\|@gmail.com` 硬编码域名过滤，改为标准邮箱格式校验；为密码增加长度校验（`8..=128`）。<br>5. 注册、登录、重置密码与 `tasks/user_create.rs` 全部接入 `ComputeGate`（Controller/Task 调用 `hash::hash_password_async(&ctx, ...)` / `hash::verify_password_async(&ctx, ...)` 或 `users::Model` 提供接收 `&AppContext`/`&RuntimeKernel` 的异步方法）。<br>6. **同步修复既有模板测试与快照**：修正 `prepare_data.rs.t:6` 与 `tests/models/users.rs.t:47, 71` 的 4 位短密码 `"1234"` -> `"12341234"`；修正 `prepare_data.rs.t:29-33` 错发 `POST /api/auth/verify` 为 `GET /api/auth/verify/{token}`；更新 `auth.rs.t:136`（`cannot_login_without_verify` 断言 `401`）、`auth.rs.t:335`（测试非法邮箱语法）及对应 `insta` 快照。 |
| **M1-3** | 补全 `production.yaml.t`、修正连接池参数与 CI 模板 | `pipi-new/setup.rhai`, `pipi-new/base_template/config/production.yaml` -> `production.yaml.t`, `development.yaml.t`, `test.yaml.t`, `.github/workflows/ci.yaml.t`, `pipi-new/tests/templates/snapshots/*` | 1. 用带生产安全默认值（`JWT_SECRET` 环境变量、`auto_migrate: false`、`binding: 0.0.0.0`、JSON 日志）的 `production.yaml.t` 替换 0 字节 `production.yaml`，并同步修改 **`pipi-new/setup.rhai:49`** 为 `gen.copy_template("config/production.yaml.t")`。 <br>2. 将 `development.yaml.t` / `test.yaml.t` 默认连接池修正为 `max_connections: 10`/`5`、`connect_timeout: 5000`、`idle_timeout: 300000`，并附带 `runtime:` 可选配置注释。<br>3. 修复 `ci.yaml.t`：移除 `actions-rs/cargo@v1` 改用直接 `cargo` 命令；修复 Node 版本为固定 LTS（`20`）；按 `settings.db` / `settings.background` 条件生成服务容器与环境变量；同步更新 `pipi-new` 快照测试。 |
| **M1-4** | 日志 URI 脱敏、`Config` 密钥脱敏与多方法路由修复 | `src/controller/middleware/logger.rs`, `src/config.rs`, `src/controller/routes.rs`, `src/controller/describe.rs` | 1. `logger.rs` 优先记录 Axum `MatchedPath` 或 `request.uri().path()`，不将原始 query string 与敏感路径 Token 明文落盘。<br>2. 为 `Config` 实现脱敏序列化（遮蔽 `auth.jwt.secret`、URI 密码、SMTP 密码等），用于 `Display` 与 `doctor --config`。<br>3. 删除 `routes.rs:82` 冗余调用；`describe.rs:30` 改用 `.captures_iter(...)` 返回完整 HTTP 方法列表，并新增 `get(a).post(b)` 单元测试。 |
| **M1-5** | 持久化队列低风险止血修复 | `src/bgworker/pg.rs`, `src/bgworker/sqlt.rs`, `src/bgworker/redis.rs` | 1. 三个后端遇到未知任务名时显式调用 `fail_job` 标记失败并移出 `processing`，不再永久卡死。<br>2. Redis `Job` 结构体新增 `#[serde(default)] pub error: Option<String>`，`fail_job` 写入 `job.error` 而**保留原始 `job.data`**（PG/SQLite 独立 `last_error` 列迁移放在 `v0.4.0` 随 `attempts`/`locked_until` 一并演进，避免 `v0.2.0` 破坏存量表结构）。<br>3. `pg_pipi_queue` 与 `sqlt_pipi_queue` 建表语句为 `id` 增加 `PRIMARY KEY`，并执行幂等 `CREATE INDEX IF NOT EXISTS` 建立 `(status, run_at)` 索引。 |
| **M1-6** | Taozi 开发者体验补齐（生成器 + 模板 + 向导） | `pipi-gen/src/lib.rs`, `pipi-gen/src/templates/actor/{0_mod,actor,test}.t`, `src/cli.rs`, `pipi-new/base_template/src/app.rs.t`, `pipi-new/src/wizard.rs`, `pipi-new/src/settings.rs` | 1. 新增 `cargo pipi generate actor <name> [--pinned]`：包含 `0_mod.t`（按 `templates/data/0_mod.t` 模式自动创建 `src/actors/mod.rs` 并向 `src/lib.rs` 注入 `pub mod actors;`），再生成 `src/actors/<name>.rs`（`#[actor]`、`#[messages]`、`NamedActor`、单测及 `register_runtime` 挂载指引）。<br>2. `pipi-new/base_template/src/app.rs.t` 增加注释版 `register_runtime` 钩子示例（同步更新 `pipi-new` 相关 `src_app_rs` 快照）。<br>3. 向导选择 `BackgroundQueue` 时支持直接复用 Postgres/SQLite 队列或显式选择 Redis 队列，避免强依赖 Redis。 |
| **M1-7** | 清理全仓库 Clippy 与编译器告警 | `src/bgworker/redis.rs`, `src/schema.rs`, `src/controller/views/engine.rs`, `src/storage/stream.rs`, `pipi-gen/src/lib.rs`, `src/controller/middleware/catch_panic.rs` | 消除全部 6 处遗留告警，确保根 Workspace 与 `pipi-new` 均以 `-D warnings` 零警告通过 Clippy。 |
| **M1-8** | 修复 `xtask`、清理 `Cargo.toml` 排除项并发布 `v0.2.0` | `Cargo.toml`, `xtask/src/bump_version.rs`, `pipi-gen/Cargo.toml`, `pipi-new/Cargo.toml`, `pipi-new/src/lib.rs`, `CHANGELOG.md`, `docs-site/` | 1. 根 `Cargo.toml:3` 将 `exclude = ["starters"]` 修正为 `exclude = ["pipi-new"]`。<br>2. 修复 `xtask bump-version` 覆盖根 crate、`pipi-gen`、`pipi-new/Cargo.toml` 与 `pipi-new/src/lib.rs::PIPI_VERSION`，移除失效 `starters/` 路径。<br>3. 补齐 `CHANGELOG.md` 的 `0.2.0` 变更说明与 `docs-site` Taozi 运行时文档。<br>4. 按依赖拓扑依次发布：`pipi-gen 0.2.0` -> `pipi-rs 0.2.0` -> `pipi-cli 0.2.0`。 |

---

### Milestone 2：`v0.3.0` —— 类型安全 HTTP 契约、统一校验与 OpenAPI 3.0.3

**目标**：吸收 `sllt/pi`“类型即契约、契约即文档”的工程优势，同时保持与原生 Axum 路由 100% 兼容，提升 API 服务的类型安全与前后端协作效率。

1. **统一校验提取器（`src/controller/extractor/validate.rs`）**：
   - 提供 `ValidJson<T>`、`ValidQuery<T>`、`ValidPath<T>`（集成 `validator`），校验失败统一返回结构化 `422 Unprocessable Entity` 错误体（可选开关兼容 RFC 9457 `ProblemDetails`）。
2. **类型化路由与 OpenAPI 3.0.3（feature `openapi`）**：
   - 引入 `TypedRoutes`（基于 `utoipa` 或 `aide` + `schemars`），允许控制器以零样板方式声明请求 DTO、响应 DTO、认证方式（`JWT` / `ApiKey`）和错误码，直接生成元数据，彻底替代脆弱的 `Debug` 字符串正则路由解析。
   - 内置 `/openapi.json` 与开发环境 `/docs`（Scalar / Swagger UI）自动挂载开关（受 `config.server.middlewares` 控制）。
3. **升级 API Scaffold 生成器（`pipi-gen`）**：
   - 为 `scaffold --api` 补齐 `PageRequest` / `PageResponse<T>` 分页约定、输入字段 `#[derive(Validate)]` 校验与 OpenAPI Schema 标注，避免默认 `list` 接口无限制 `Entity::find().all()` 拖垮数据库。

---

### Milestone 3：`v0.4.0` —— 生产级持久化队列引擎与事务发件箱（Outbox）

**目标**：将 `bg_pg` / `bg_sqlt` / `bg_redis` 从基础轮询模型演进为具备工业级至少一次（At-Least-Once）投递语义的可靠任务引擎，并与 `QueueSupervisorActor` 协同。

1. **统一持久化元数据模型**：
   - 为队列任务引入独立状态列/字段：`attempts`、`max_attempts`、`locked_by`、`locked_until`、`last_error`，**严格隔离业务 `task_data` 与执行元数据**。
2. **租约心跳与自动僵尸回收**：
   - `QueueSupervisorActor` 管理租约续期协程与后台回收定时器，Worker 进程异常崩溃后，超时任务在 `locked_until` 到期后自动回队，不再依赖人工触发 `cargo pipi jobs requeue`。
3. **指数退避重试与死信队列（DLQ）**：
   - 为 `BackgroundWorker` trait 提供可覆写的 `retry_policy()`（最大次数、指数退避基数 + 随机抖动），耗尽次数后转入 `JobStatus::Dead` 并保留完整原始参数与最后错误栈，支持 CLI 定向重放。
4. **Redis 队列现代化**：
   - 配置新增 `key_prefix`（默认按 `app_name` 命名空间隔离），解锁安全按前缀清理。
   - 使用 Redis `ZSET` 实现精确的 `run_at` 延迟队列与定时投递 Lua 脚本。
   - 全量使用游标式 `SCAN` 替代阻塞主线程的 `KEYS`（`src/bgworker/redis.rs:476, 483, 588`）。
5. **事务性发件箱（Transactional Outbox）**：
   - 新增 `BackgroundWorker::perform_later_in_txn(txn, args)`（支持 PG / SQLite 队列与业务 DB 同库事务原子提交），消除“业务库提交成功但消息入队失败”的双写一致性隐患。

---

### Milestone 4：`v0.5.0` —— 实时有状态网关（WS/SSE + Taozi）、安全深化与集群观测

**目标**：充分释放 `taozi` Erlang/OTP 风格运行时在长连接、有状态会话、实时流与多节点集群中的核心差异化优势。

1. **WebSocket / SSE Actor 网关（`pipi::runtime::ws`、`pipi::runtime::sse`）**：
   - 提供开箱即用的 Axum 升级桥接：每个 WebSocket / SSE 连接自动绑定至受监督/受监控的 Taozi 会话 Actor，内置心跳保活、有界出站邮箱背压策略（断慢消费者/丢弃/阻塞可选）与连接断开自动 `Down` 清理，适用于实时协作房间、推送中心、AI 流式 Agent 会话等场景。
2. **`taozi-observer` 运维诊断端点与指标导出**：
   - 基于默认已启用的 `taozi-observer`，提供受认证保护的可选管理端点 `/_admin/runtime`，实时展示监督树拓扑、各 Actor 邮箱积压深度、重启计数、同步调用死锁环快照及 Prometheus 指标格式导出。
3. **配置驱动的分布式 Actor 集群（`actor-cluster` + `actor-etcd`）**：
   - 在 `RuntimeConfig` 中增加 `cluster:` 配置块（节点名、监听地址、etcd/种子节点发现配置），支持零样板代码开启跨节点 `NodeRegistry` 与位置透明的远程 Actor 路由，配套多节点集成测试与示例。
4. **认证与安全体系深化**：
   - 模板与框架支持 **API Key 前缀 + 哈希存储**（数据库仅存 `key_prefix` 与 SHA-256/Argon2 摘要，不再存明文 `lo-{uuid}`）。
   - 提供基于内存令牌桶 Actor 或 Redis 滑动窗口的内置限流中间件。
   - 补齐 JWT Refresh Token 轮换与吊销钩子接口。

---

## 4. 工程质量门禁与发版规范

### 4.1 合并与发版前必跑验证矩阵

```bash
# 1. 代码格式与双 Workspace 零告警静态检查
cargo fmt --all -- --check
cargo fmt --manifest-path pipi-new/Cargo.toml --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --manifest-path pipi-new/Cargo.toml --all-targets -- -D warnings

# 2. 核心单元测试与 Taozi 微内核端到端回归
cargo test -p pipi-rs --lib -- --skip redis::tests
cargo test -p pipi-rs --test taozi_kernel
cargo test -p pipi-rs --test error_responses --test queue_submission --test mod
cargo test -p pipi-rs --features cache_redis --test redis_clear_boundaries

# 3. 关键 Feature 组合编译验证
cargo check -p pipi-rs --no-default-features --features cache_redis
cargo check -p pipi-rs --no-default-features --features bg_redis
cargo check -p pipi-rs --features "embedded_assets,actor-cluster,actor-etcd,actor-erlang"

# 4. 生成器与独立 pipi-cli 脚手架快照 + 真实编译冒烟验证
cargo test -p pipi-gen
cargo test --manifest-path pipi-new/Cargo.toml
# 使用 PIPI_DEV_MODE_PATH 生成 RestApi (SQLite) 与 Lightweight 项目并执行 cargo test
```

### 4.2 Crate 发布顺序（严禁颠倒）

由于存在显式版本依赖链且 `pipi-cli` 位于独立 Workspace，发布任何版本（如 `v0.2.0`）必须严格按以下顺序执行：

1. 运行 `cargo xtask bump-version 0.2.0` 并核对 `Cargo.toml`、`pipi-gen/Cargo.toml`、`pipi-new/Cargo.toml`、`pipi-new/src/lib.rs`（`PIPI_VERSION`）四处版本完全一致。
2. 依次验证并发布：
   1. `cargo publish -p pipi-gen --dry-run` -> `cargo publish -p pipi-gen`（等待 crates.io 索引生效）
   2. `cargo publish -p pipi-rs --dry-run` -> `cargo publish -p pipi-rs`（等待 crates.io 索引生效）
   3. `cargo publish --manifest-path pipi-new/Cargo.toml --dry-run` -> `cargo publish --manifest-path pipi-new/Cargo.toml`
3. 打 Git Tag `v0.2.0` 并同步推送 Release Notes。
