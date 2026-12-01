# Pipi × Taozi 内核级融合架构设计（Route 1）

设计日期：2026-11-30  
关联文档：[架构审查与开发方案](pipi-development-plan.md)  
发布底座：`taozi = "0.1.0"`（已发布 crates.io / `rsproxy.cn`，Edition 2024，MSRV `1.88+`，统一 `Message::Reply` 接口）  
实现状态：Stage 1 与 Stage 2 已落地于 `src/runtime/`（`extractor` / `compute` / `async_jobs` / `daemon` / `queue` / `cron`）并接入 `AppContext`、`boot.rs`、`monitoring.rs`、`hash.rs`、`bgworker/mod.rs`、`scheduler.rs` 与 `pipi-new/base_template/Cargo.toml.t`，通过 `tests/taozi_kernel.rs` 24/24 端到端回归。

目标：将 `taozi` 确立为 `pipi-rs` 的**内置单进程有状态监督微内核（Stateful Supervision Microkernel）**，把 Go 侧 `pi + tao` 验证成熟的监督树心智模型完整带入 Rust，同时释放 Rust 独有的**零堆分配本地调用（`RawCallSlot`）**与**同进程绑核 `!Send` 状态机（Tier B `Pinned`）**上限，一次性系统化根治无界后台任务、停机竞态、Argon2 阻塞执行器、持久队列监督与调度器重入等核心运行时缺陷。

---

## 一、设计边界与四条核心公理

一套好内核设计首先在于**克制**——明确什么归 `taozi`，什么保持原生直通：

1. **无状态 HTTP 直通公理（Zero-Hop Stateless Path）**
   普通业务 CRUD 继续保持 `Axum Router -> Extractor -> Service / SeaORM` 原生直通，**绝不为无状态请求强套一层 Actor 邮箱**；只有有状态领域模型、并发门控、后台守护、队列消费、定时调度与实时流才进入 `ActorSystem`。
2. **执行期监督与持久化落盘正交公理（Supervision ≠ Durability）**
   `taozi` 接管进程内的**监督树、有界邮箱背压、崩溃重启预算、`Poisoned` 脏状态隔离与分片定时器**；跨进程重启的 `at-least-once` 持久保证仍由 PostgreSQL / SQLite / Redis 队列表或事务 Outbox 承担，绝不把内存信箱包装成持久化队列。
3. **零全局单例与多实例测试隔离公理（Instance-Isolated Kernel）**
   严格继承 `taozi/src/system.rs` 的零全局单例设计：每个 `AppContext` 持有独立的 `ActorSystem` 与 `LifecycleCoordinator`，单进程内并发运行数十个 `axum-test` 测试实例零串扰。
4. **“先停根树、再停底座”两阶段停机公理（Root-Stop Before System-Shutdown）**
   深度核对 `../taozi/src/system.rs`（`ActorSystem::shutdown`）与 `../taozi/src/supervision.rs`（`shutdown_all_children_reverse`）源码可见：
   - 直接调用 `sys.shutdown(timeout)` 会向注册表快照中的**所有 Actor 同时并发广播** `StopReason::Shutdown`（打平父子依赖顺序）；
   - 而先停止根监督器 `root_pid.stop()` 会触发 `shutdown_all_children_reverse`，**严格按子代注册逆序逐棵子树等待 `term_signal.wait_done()`**，全部停毕并回调 `PipiRootSupervisor::on_stop` 后，再调 `sys.shutdown(remaining)` 回收底层 `ShardedTimers`、`SharedExecutor` 与 `PinnedShards` 绑核线程。

> [!IMPORTANT]
> **两阶段停机顺序不可颠倒**：如果跳过 `root_pid.stop()` 直接调 `sys.shutdown()`，在途队列 Worker 或业务 Actor 完成尾包收尾时所依赖的下游算力池（`pipi/compute`）和进程内异步池（`pipi/async_jobs`）会同时收到停机指令提前关闭，引发优雅停机阶段的资源提前销毁竞态。

---

## 二、内核监督树拓扑与逆序停机编排

每个 Pipi 应用启动时，在 `ActorSystem` 顶层唯一挂载一棵路径为 `"pipi"` 的根监督器 **`PipiRootSupervisor`**（`Strategy::OneForOne`），并**严格按底层依赖正序**派生 5 棵一级子监督树：

```mermaid
flowchart TD
    Sys["ActorSystem (AppContext.actors)"] --> Root["PipiRootSupervisor ('pipi')"]
    
    Root -->|"1. 最先启动 / 第 5 顺位最后停"| Compute["ComputePool ('pipi/compute')<br/>有界 Argon2 与 CPU 门控"]
    Root -->|"2. 次先启动 / 第 4 顺位停止"| AsyncJobs["AsyncJobPool ('pipi/async_jobs')<br/>BackgroundAsync 有界异步池"]
    Root -->|"3. 业务层启动 / 第 3 顺位停止"| AppSup["AppSupervisor ('pipi/app')<br/>业务 Shared / Pinned(!Send) Actors & Daemons"]
    Root -->|"4. 消费层启动 / 第 2 顺位停止"| QueueSup["QueueSupervisor ('pipi/queue')<br/>PG/SQLite/Redis Poller + WorkerPool + Lease 续租"]
    Root -->|"5. 触发层最后启 / 第 1 顺位最先停"| CronSup["CronSupervisor ('pipi/cron')<br/>独立防重入 CronJobActors"]

    AppSup --> BizA["Shared Actors (Tier A)"]
    AppSup --> BizB["Pinned !Send Actors (Tier B Shard 0..N)"]
    AppSup --> Daemons["DaemonRunners (Fatal / Restart / Degrade)"]
```

### 为什么必须是这个挂载顺序？
利用 `taozi` 的 `shutdown_all_children_reverse` 保证 **`child[i]` 完全停稳后才开始停 `child[i - 1]`**：
1. **`pipi/cron` 最先停**：第一时间切断定时任务触发源，不再向 `queue`、`async_jobs` 或 `app` 注入新负载。
2. **`pipi/queue` 第二个停**：先停 `Poller` 拉新，等待已在途执行的持久化 Job 完成状态回写与最后一次 Lease 释放；此时若 Job 内部调用了业务 Actor 或 `async_jobs`，下游依然存活。
3. **`pipi/app` 第三个停**（且排在 Axum HTTP 在途请求 Drain 完成之后）：业务自定义 Actor 与常驻守护协程执行优雅落盘与 `on_stop` 清理。
4. **`pipi/async_jobs` 第四个停**：把 HTTP 尾包或业务 Actor `on_stop` 阶段投递的进程内异步任务全部排空（或触发 `on_undelivered` 死信记录）。
5. **`pipi/compute` 最后停**：确保任何在途登录/验签请求都不会遇到算力池提前消失。

---

## 三、五阶段统一生命周期状态机（统一多模式启动回滚与优雅停机）

替代当前 [src/boot.rs](src/boot.rs) 中分散的 `match (router, worker)` 与丢弃句柄的 `tokio::spawn`，由 `LifecycleCoordinator` 统一驱动 **`ServerOnly`、`ServerAndWorker`、`WorkerOnly`、`All`** 四种模式：

```mermaid
stateDiagram-v2
    [*] --> Configuring: load_config + 预检
    Configuring --> Starting: create_context + PipiRootSupervisor 正序装配
    Starting --> Rollback: 任一子树 / bind / wait_ready 失败
    Rollback --> [*]: 已启动子树逆序停止 + 关闭连接池 + 返回 Err
    Starting --> Ready: 所有 required 子树与 wait_ready Daemon 就绪
    Ready --> Quiescing: SIGINT / SIGTERM 或 Fatal Daemon 触发停机
    Quiescing --> TreeStopping: /_readiness=503 + Cron/Poller 停拉新 + Axum HTTP Drain 完毕
    TreeStopping --> InfraClosing: root_pid.stop() 逆序停完 5 大子树 + H::on_shutdown
    InfraClosing --> [*]: sys.shutdown() 回收执行器/绑核线程 + 关闭 DB/Redis
```

```mermaid
sequenceDiagram
    participant Signal as Signal / FatalFault
    participant Coord as LifecycleCoordinator
    participant Probe as /_readiness
    participant Axum as Axum HTTP Server
    participant Root as PipiRootSupervisor
    participant Infra as ActorSystem & DB/Redis

    Signal->>Coord: 触发停机 (携带总预算 shutdown_timeout)
    Coord->>Probe: 原子切换 Phase = Quiescing (立即返回 HTTP 503)
    Coord->>Root: 通知 CronSup 与 QueuePoller 停止拉新 (Ingress Freeze)
    Coord->>Axum: 停止 accept 新连接，排空在途 HTTP 请求 (bounded http_drain_timeout)
    Axum-->>Coord: 在途 HTTP 请求排空完成 (期间 compute/async_jobs/app 保持可用!)
    Coord->>Root: root_pid.stop() 启动严格逆序停树
    Note over Root: cron -> queue -> app -> async_jobs -> compute 逐级等待完成
    Root-->>Coord: on_stop 触发 root_stopped Notify
    Coord->>Infra: 执行 H::on_shutdown(&ctx)
    Coord->>Infra: ctx.actors.shutdown(remaining_budget) 停 Timers/Executor/PinnedShards
    Coord->>Infra: 关闭 SeaORM DB / Redis 连接池并退出
```

### 关键工程细节：测试环境的零泄漏保障
- 在 `Environment::Test` 下，`SystemBuilder` 默认设为 **`worker_count(1)`、`pinned_shards(0)`**（不额外拉起绑核 OS 线程，100% 兼容 `#[tokio::test]` 默认单线程 `current_thread` 运行时）。
- 在 [src/testing/request.rs](src/testing/request.rs) 的测试闭包退出前自动调用 `ctx.shutdown().await`；对于直接调用 `tests_cfg::app::get_app_context()` 的裸单测，由于 `pinned_shards = 0`，随测试 Tokio Runtime 销毁自动回收，零后台线程泄漏。

---

## 四、核心公开 API 与 Axum 零样板融合

### 4.1 兼容性与轻量级 `AppContext`

`taozi::ActorSystem` 内部仅为一个 `Arc<SystemInner>`，`Clone` 开销为单次原子计数（`O(1)`）。为保证存量测试与业务代码中直接修改 `ctx.config.*` 的 100% 源码兼容性，保留 `pub config: Config` 不变，新增 `pub actors: taozi::ActorSystem` 与 `pub runtime: Arc<RuntimeKernel>`：

```rust
#[derive(Clone, FromRef)]
pub struct AppContext {
    pub environment: Environment,
    #[cfg(feature = "with-db")]
    pub db: DatabaseConnection,
    pub queue_provider: Option<Arc<bgworker::Queue>>,
    pub config: Config,
    pub mailer: Option<EmailSender>,
    pub storage: Arc<Storage>,
    pub cache: Arc<cache::Cache>,
    pub shared_store: Arc<SharedStore>,
    /// 内置 Taozi 双模 Actor 运行时（实例隔离，无全局单例）
    pub actors: taozi::ActorSystem,
    /// 统一生命周期、就绪探针、异步池与有界算力门控句柄
    pub runtime: Arc<RuntimeKernel>,
}
```

### 4.2 Axum 原生类型化 Extractor：`ActorHandle<A>`

让业务开发者在 Axum Handler 中调用任意 `Shared` 或 `Pinned (!Send)` Actor 像提取 `State` 一样自然，且稳态 **`0` 堆分配**：

```rust
/// 绑定默认逻辑注册路径的业务 Actor 可选实现该 Trait（也可由宏 `#[pipi_actor(path = "pipi/app/order_book")]` 生成）
pub trait NamedActor: taozi::Actor {
    const PATH: &'static str;
}

/// 零锁 Axum Extractor：从 AppContext.actors 解析稳定逻辑路径句柄 ActorRef<A>
pub struct ActorHandle<A: taozi::Actor>(pub taozi::ActorRef<A>);

impl<A: NamedActor> FromRef<AppContext> for ActorHandle<A> {
    fn from_ref(ctx: &AppContext) -> Self {
        let actor_ref = ctx
            .actors
            .actor_ref::<A>(A::PATH)
            .expect("NamedActor::PATH must be a valid Taozi logical path");
        Self(actor_ref)
    }
}
```

**业务 Controller 使用体验**（目标 Actor 内部哪怕持有 `Rc<RefCell<...>>` 跑在 Tier B 绑核线程上，Handler 代码也完全相同）：

```rust
async fn place_bid(
    State(ctx): State<AppContext>,
    ActorHandle(book): ActorHandle<PinnedOrderBook>,
    Json(req): Json<PlaceBidReq>,
) -> pipi::Result<Response> {
    // 稳态 0 堆分配本地调用；若 OrderBook 崩溃重启，PreserveRef 自动无损切换新化身！
    let depth = book
        .call_timeout(PlaceBid { price: req.price, qty: req.qty }, Duration::from_secs(2))
        .await
        .map_err(pipi::Error::from_call_error)?;
    format::json(PlaceBidRes { depth })
}
```

### 4.3 `Hooks::register_runtime`：兼顾一等 Actor 与 Go `pi` 式声明式守护协程

在 [src/app.rs](src/app.rs) 的 `Hooks` 中新增带默认空实现的钩子（100% 兼容不写 Actor 的存量 CRUD 应用）：

```rust
#[async_trait]
pub trait Hooks: Send {
    // ... 现有方法保持兼容 ...

    /// 注册业务有状态 Actor（Shared / Pinned）与受监督常驻后台协程（Daemons）
    async fn register_runtime(_reg: &mut RuntimeRegistry, _ctx: &AppContext) -> Result<()> {
        Ok(())
    }
}
```

`RuntimeRegistry` 同时支持两种抽象层次：

1. **原生强类型双模 Actor（挂载于 `pipi/app/<name>`）**：
   - `reg.spawn_actor(name, factory, opts)`（Tier A `Shared`）
   - `reg.spawn_pinned_actor(shard, name, factory, opts)` / `reg.spawn_sharded_actor(key, name, factory, opts)`（Tier B `Pinned !Send`）
   - 默认开启 `RestartPolicy::Permanent` + `MailboxRestartPolicy::PreserveRef`，崩溃重启期间发往 `ActorRef` 的在途消息严格按 FIFO 无损过户给新化身。
2. **声明式常驻守护任务 `reg.add_daemon`（对齐 Go `pi.AddWorker`）**：
   面向不想写消息结构体、只想跑一个受监督常驻循环（如 Outbox Relayer、CDC 监听、外部流消费）的常见业务场景：

```rust
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SupervisionMode {
    /// 异常退出或 panic 时不重试，立即通知 LifecycleCoordinator 触发全应用优雅停机并返回致命错误
    #[default]
    Fatal,
    /// 指数退避 + Full Jitter 自动重启；滑窗超出 max_restarts 后升级为触发全应用停机
    Restart,
    /// 旁路非核心任务：超出重启预算后停止自身并标记为 Degraded，主服务继续健康运行
    Degrade,
}

#[derive(Clone, Debug)]
pub struct DaemonPolicy {
    pub mode: SupervisionMode,
    /// 为 true 时：未就绪或处于退避重启窗口期间，使 `/_readiness` 返回 503
    pub required: bool,
    /// 为 true 时：应用启动阶段等待本协程显式调用 `daemon_ctx.mark_ready()`；未调即提前返回视为启动失败
    pub wait_ready: bool,
    pub backoff_initial: Duration,     // 默认 200ms
    pub backoff_max: Duration,         // 默认 30s (Full Jitter)
    pub healthy_reset_after: Duration, // 默认 60s（稳定运行满该时长重置退避阶数）
    pub max_restarts: usize,           // 默认 5
    pub restart_window: Duration,      // 默认 60s
    pub shutdown_timeout: Duration,    // 默认 10s
}
```

> [!NOTE]
> `DaemonRunner` 底层就是一个运行在 `pipi/app` 下的标准 `taozi::Actor`：通过 `ctx.pipe` 驱动异步闭包、`ctx.send_after` 实现无阻塞退避重试定时器、`CancellationToken` 联动 `on_stop` 优雅停机，无需额外造第二套监督轮子。

---

## 五、四大内置后台子系统的内核化重构细节

### 5.1 进程内有界任务池 `pipi/async_jobs`（替代裸 `tokio::spawn`）

- **现状缺陷**：[src/bgworker/mod.rs](src/bgworker/mod.rs) 在 `WorkerMode::BackgroundAsync` 下直接裸 `tokio::spawn`，既无并发上限也无队列上限，停机直接丢失在途任务。
- **重构方案**：
  - `pipi/async_jobs` 监督 `N` 个 `AsyncJobWorker` 子 Actor（默认 `concurrency = available_parallelism()`，每个邮箱有界容量 `mailbox_capacity`）。
  - 保留现有 `BackgroundWorker::perform_later(&ctx, args) -> Result<()>` 签名：默认采用非阻塞快投，若所有 Worker 邮箱均满，立即返回 `Err(Error::Overloaded)`（不再无界堆积内存！）；同时新增 `perform_later_wait(&ctx, args, timeout)` 支持异步背压等待。
  - 每个作业由 `AsyncJobWorker` 通过 `#[message(async)]`（底层自带 `CatchUnwindFuture` panic 捕获与 `Poisoned` 重建）执行，未消费消息在强制停机超时的极端情况下触发 `on_undelivered` 记录结构化死信日志。

### 5.2 有界 Argon2 算力门控 `pipi/compute`（防止阻塞 Tokio 执行器）

- **现状缺陷**：[src/hash.rs](src/hash.rs) 在 async 请求路径直接同步计算 Argon2id，突发并发登录即可阻塞全部 Tokio 工作线程。
- **防坑设计（取消安全的并发许可控制）**：
  - **绝不在 `taozi` 同步 handler 内直接跑 Argon2**（违反 `taozi` 同步循环严禁阻塞 OS 线程的红线）。
  - `ComputeGateActor` 的**有界业务邮箱**（默认 `max_pending = 128`）充当等待队列上限，入口强制校验密码字节长度（如 `<= 1024B`，防超长输入 DoS）。
  - Actor 内部维护 `in_flight: usize` 与 `max_concurrency: usize`（默认 `(num_cpus / 2).max(1)`）及 `VecDeque<PendingHashJob>`：
    1. 收到请求时先 `ctx.defer()` 摘取 `ReplyTicket`；
    2. 若 `in_flight < max_concurrency`，立即 `in_flight += 1` 并通过 **`ctx.pipe(tokio::task::spawn_blocking(...), on_complete)`** 提交到阻塞线程池；否则推入有界等待队列；
    3. **关键安全性**：只有当 `spawn_blocking` 真正计算完毕、经隔离 `sys_queue` 回调 `on_complete` 时，才执行 `in_flight -= 1` 并拉起队列下一项！**哪怕前端 HTTP 客户端中途断开取消了 `CallFuture`，仍在 CPU 上运行的 Argon2 任务绝不会提前错误释放并发许可！**

### 5.3 持久队列消费者监督与 Lease 续租 `pipi/queue`（队列消费层监督演进）

- **职责划分**：PostgreSQL / SQLite / Redis 仍负责作业存储与原子状态更新；消费侧循环全部迁入 `pipi/queue` 监督子树：
  - **`QueuePollerActor`**：仅当收到空闲 `QueueSlotWorker` 的 `Demand` 信号时才去数据库 `dequeue`，彻底杜绝“盲轮询空转”与“拉取过多缓存在内存导致其他节点饥饿”。停机进入 `Quiescing` 时立即停止拉新。
  - **`QueueSlotWorker`（`OneForOne` 监督）**：
    1. 领到带 `(job_id, lease_token)` 的任务后，用 `ctx.send_after(lease_interval, RenewLease { job_id, lease_token })` 启动周期性续租（基于 `taozi` 分片 `DelayQueue` 与零 Span 嵌套泄漏）；
    2. 通过 `ctx.pipe` 执行业务 `BackgroundWorker::perform`；
    3. 若业务 handler 发生 `panic!`，`QueueSlotWorker` 立即标记 `Poisoned` 并销毁（自动终止该实例绑定的续租定时器！），父监督器按退避预算拉起干净新 Worker，而数据库侧租约到期后自动安全回收，旧 `lease_token` 无法覆盖新代次结果。

### 5.4 Actor 化防重入 Cron 调度器 `pipi/cron`（替代 `tokio-cron-scheduler` 与 `duct_sh`）

- **重构方案**：移除 `tokio-cron-scheduler` 与同步阻塞的 `duct_sh`，每个定时任务对应 `pipi/cron/<job_name>` 下的一个独立 **`CronJobActor`**：
  - **执行目标双支持**：
    1. **原生进程内 `Task`（新增推荐模式）**：直接复用当前进程的 `AppContext` 通过 `ctx.pipe` 异步执行 `Tasks::run`，零子进程 fork 开销；
    2. **外部命令模式**：默认使用结构化 `tokio::process::Command`（参数数组直传，安全支持含空格二进制路径，`kill_on_drop(true)` 配合超时与停机回收子进程）；仅在显式配置 `shell: true` 时才调用 `sh -c`。
  - **天然防重入策略**：单 `CronJobActor` 串行状态机直接内建 `OverlapPolicy::{SkipIfRunning, QueueNext, AllowConcurrent(usize)}` 与单次执行 `timeout`，单个 Cron 任务异常或 panic 完全隔离在该子 Actor 内。

---

## 六、错误映射、三态探针与 `taozi-observer` 可观测性

### 6.1 正交错误语义到 HTTP 协议的精确映射

在 [src/errors.rs](src/errors.rs) 中引入结构化运行时错误分支（保持与 `Error::WithBacktrace` 状态码透传契约一致）：

| `taozi` 错误来源 | `pipi::Error` 变体 | HTTP 状态码 | 说明 |
| --- | --- | :---: | --- |
| `CallError::Rejected(E)` | 业务自定义转换 / `BadRequest` / 领域码 | `4xx`（业务定） | 预期内业务拒绝，**绝不触发 Actor 重启** |
| `SendError::MailboxFull` / `CapacityError` | `Error::Overloaded` | `429` | 邮箱或算力门控满载快拒，保护进程内存与延迟 |
| `CallFailure::Timeout` | `Error::Timeout` | `504` | Actor 调用或下游超时 |
| `CallFailure::ProcessCrashed` / `SendError::Closed` / `SendError::SystemShutdown` | `Error::ServiceUnavailable` | `503` | 目标子系统故障恢复中、已降级或节点正在优雅停机排空 |

### 6.2 三态健康探针升级（增强 [src/controller/monitoring.rs](src/controller/monitoring.rs)）

- **`/_ping`**：轻量存活探针（`200 OK`）。
- **`/_health`**：检查 `RuntimeKernel` 是否发生未恢复致命错误，以及当 `config.runtime.deadlock_check` 启用时调用 `ctx.actors.detect_deadlock_cycles()`（`taozi` 16 分片 Tarjan `O(V+E)` 同步等待环检测）。
- **`/_readiness`**：
  1. 若 `LifecyclePhase != Ready`（启动中或已收到停机信号进入 `Quiescing`），**零 I/O 立即返回 `503`**，通知负载均衡摘流；
  2. 若任一 `required: true` 的 `Daemon` 处于未就绪、退避重启或 `Degraded` 状态，立即返回 `503`；
  3. 对 DB / Queue / Cache 执行带独立超时的 `ping()` 检查。

### 6.3 可观测性与链路追踪串联（`taozi-observer`）

- 当启用 `actor-observer` feature（默认开启轻量 `TracingObserver`，Web/TUI 按需挂载）：
  - `SystemBuilder` 自动挂载 `taozi_observer::TracingObserver`：HTTP 请求进入 Axum 时生成的 `request_id` Span，在调用 `actor.call(...)` / `perform_later(...)` 时通过 Root-Span + `follows_from` Link 自动关联，且百万次 `send_after` 自循环保持 `O(1)` 恒定 Span 深度、零内存泄漏。
  - 在开发环境（或未来 `0.10` 受鉴权保护的 Ops 模块）支持一键开启嵌入式 `WebObserverServer`（或将 `SystemSnapshotDto` / `inspect_actor` 挂载到 Pipi 管理路由），实时查看监督树、邮箱水位、死锁环及 `!Send` 绑核 Actor 的内部 JSON 状态。

---

## 七、工具链、Cargo 依赖与 Feature 矩阵

### 7.1 工具链与版本基线

- 根 `[workspace.package]` 保持 **`edition = "2021"`**（零破坏兼容 `pipi-gen`、`std::env::set_var` 及 `pipi-new` 既有快照），将 MSRV 升级至 **`rust-version = "1.88"`**（Rust 1.88+ 跨 Edition 无缝编译 `taozi = "0.1.0"` 的 Edition 2024 crate）。
- 保留 `pipi` 工作区 `thiserror = "1"`，与 `taozi` 内部 `thiserror = "2"` 和平共存，零冗余改动。

### 7.2 Cargo Feature 矩阵设计

保持核心极简，直接从 crates.io 依赖 `taozi = "0.1.0"`，高阶分布式与跨语言能力全部可选：

```toml
[features]
default = [
    "auth_jwt",
    "cli",
    "with-db",
    "cache_inmem",
    "bg_redis",
    "bg_pg",
    "bg_sqlt",
    "actor-observer", # 默认接入零嵌套 TracingObserver
]
# Taozi 可选扩展能力（核心 `taozi = "0.1.0"` 直接位于 [dependencies]）
actor-observer = ["dep:taozi-observer"]
actor-cluster  = ["dep:taozi-cluster"]
actor-etcd     = ["dep:taozi-etcd"]
actor-erlang   = ["dep:taozi-erlang"]
```

### 7.3 脚手架依赖同步

`pipi-new/base_template/Cargo.toml.t` 默认加入 `taozi = { version = "0.1" }`，保证新生成的业务应用可以直接使用 `#[derive(Actor)]` / `#[messages]` 过程宏（宏生成代码引用 `::taozi::...`）。

---

## 八、实施状态与后续演进衔接

详细发版节奏与全仓任务排期已统一收口至 [pipi-development-plan.md](pipi-development-plan.md)：

| 阶段 | 状态 | 核心交付内容 | 验收 / 对应里程碑 |
| --- | :---: | --- | --- |
| **Stage 1**<br>微内核植入 | **已完成** | 1. 保持 `edition = "2021"` 并升级 MSRV 至 `rust-version = "1.88"`，引入 `taozi = "0.1.0"` 与可选 `actor-*` features<br>2. 落地 `AppContext.{actors,runtime}`、`PipiRootSupervisor`、三阶段停机与启动回滚<br>3. 落地 `ActorHandle<A>`、`Hooks::register_runtime`、`add_daemon`（`Fatal`/`Restart`/`Degrade` + `/_readiness` 联动）与 `/_health` 死锁环检测 | `tests/taozi_kernel.rs` 24/24 用例连续 3 轮全绿，全 feature 组合 `cargo check` 通过 |
| **Stage 2**<br>内置池与调度重构 | **已完成** | 1. 落地 `pipi/compute` 有界 Argon2 算力门控（`hash_password_async` / `verify_password_async` + 取消安全许可计数）<br>2. 落地 `pipi/async_jobs` 有界进程内任务池与 `perform_later_wait`<br>3. 落地 `pipi/cron` 防重入 `CronSupervisorActor`（移除 `tokio-cron-scheduler` 与 `duct_sh`）与 `pipi/queue` 外层消费者监督 | `pipi-rs` 全量单测、`taozi_kernel` 与 `pipi-new` 模板快照全绿 |
| **Stage 3**<br>脚手架生成器与 Lease 队列演进 | **已排期** | 1. `pipi-gen` 新增 `cargo pipi generate actor <name> [--pinned]` 与 `base_template` 接入 `ComputeGate` / `register_runtime`（见 `v0.2.0` `M1-2`、`M1-6`）<br>2. 持久化队列升级 Lease 心跳续租、自动僵尸回收、退避重试/DLQ 与事务 Outbox（见 `v0.4.0`）<br>3. WebSocket/SSE Actor 网关、`taozi-observer` 运维端点与配置驱动分布式集群（见 `v0.5.0`） | 见 [pipi-development-plan.md](pipi-development-plan.md) 第 3、4 节 |
