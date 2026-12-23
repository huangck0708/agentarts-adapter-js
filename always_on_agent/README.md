# 常驻 Agent · Always-on Agent

Colink 异步长任务与定时触发的[详细设计、跨模块契约、报文样例及验收计划](docs/README.md)适用于后续实现。外部协议与真实环境验证状态见[联调清单](docs/decisions/external-dependencies.md)。

项目使用单个 Rust 包 `always-on-agent`。本目录的 [Cargo.toml](Cargo.toml) 统一管理依赖，[src/lib.rs](src/lib.rs) 声明 9 个业务模块。每个模块在自己的目录内维护公开接口、实现和测试。

同一个包构建两个可执行程序。[`agent-runtime`](src/bin/agent-runtime.rs) 对应入站与执行沙箱，[`dispatcher`](src/bin/dispatcher.rs) 对应出站投递沙箱。当前两个入口会打印程序名、版本和职责后退出，供验证编译和打包。HTTP 监听、任务消费、数据库接入和实际投递仍待实现。

## 模块职责

各模块的公开接口定义在 `mod.rs`，对应的单元测试保存在同一目录的 `tests.rs`。

| 模块 | 测试 | 职责 |
| --- | --- | --- |
| [api_handler](src/api_handler/mod.rs) | [测试](src/api_handler/tests.rs) | HTTP、Webhook、CoLink 接入，验签、归一化、回复反查、落库后 ACK 和唤醒 |
| [dispatcher](src/dispatcher/mod.rs) | [测试](src/dispatcher/tests.rs) | 领取消息、渠道适配、投递确认、重试、死信和投递记录 |
| [correlation](src/correlation/mod.rs) | [测试](src/correlation/tests.rs) | 投递后登记 thread 与审批卡锚点，回复时反查 |
| [inbox](src/inbox/mod.rs) | [测试](src/inbox/tests.rs) | 事件模型、去重、领取、续租、状态回写和 Inbox 表结构 |
| [outbox](src/outbox/mod.rs) | [测试](src/outbox/tests.rs) | 事务入队、主动通知、按序领取、投递状态和 Outbox 表结构 |
| [session_log](src/session_log/mod.rs) | [测试](src/session_log/tests.rs) | 追加会话事件、校验序号、按时间点读取快照 |
| [worker](src/worker/mod.rs) | [测试](src/worker/tests.rs) | 优先级、同会话合并、会话选择、[调用 DSH](src/worker/invocations.rs)、结果结算和失败恢复 |
| [lakebase](src/lakebase/mod.rs) | [测试](src/lakebase/tests.rs) | 连接管理、身份策略、事务和[统一数据库迁移](src/lakebase/migrations/README.md) |
| [memory](src/memory/mod.rs) | [测试](src/memory/tests.rs) | 消费会话日志，提取用户偏好、检索上下文和定期精炼记忆 |

Worker 通过 `/invocations` 调用 DSH Adapter，Outbox 提供主动通知写入能力。两个常驻沙箱分别装配入站执行和出站投递模块。

## 目录结构

```text
always_on_agent/
├── Cargo.toml                   唯一的包配置和依赖清单
├── Cargo.lock                   依赖版本锁定
├── README.md
└── src/
    ├── lib.rs                   顶层模块声明
    ├── bin/
    │   ├── agent-runtime.rs     API Handler 与 Worker 的启动入口
    │   └── dispatcher.rs        Dispatcher 的启动入口
    ├── api_handler/
    ├── correlation/
    ├── dispatcher/
    ├── inbox/                   以 Inbox 为例，各模块均有以下两个文件
    │   ├── mod.rs               公开类型、trait 和子模块声明
    │   └── tests.rs             本模块的单元测试
    ├── outbox/
    ├── session_log/
    ├── worker/
    │   ├── mod.rs
    │   ├── invocations.rs       DSH 调用接口
    │   └── tests.rs
    ├── memory/
    └── lakebase/
        ├── mod.rs
        ├── tests.rs
        └── migrations/          全项目唯一的数据库迁移目录
```

## 并行开发约定

- **新增功能**在所属模块内拆文件并在该模块的 `mod.rs` 中声明。例如新渠道放在 `src/dispatcher/connectors/`，新入站来源放在 `src/api_handler/sources/`。只有新增或移除顶层模块才需要改 `src/lib.rs`。
- **跨模块调用**通过公开接口，例如 Worker 使用 `use crate::inbox::InboxConsumer;`。实现细节默认私有。变更接口时先补兼容入口和测试，再迁移调用方。
- **模块测试**在 `mod.rs` 中通过 `#[cfg(test)] mod tests;` 加载。测试替身由调用方在自己的 `tests.rs` 中维护。用例增多时可将该文件拆成 `tests/mod.rs` 和多个用例文件。
- **依赖变更**集中修改根 `Cargo.toml`，需要时一并提交 `Cargo.lock`。普通模块内改动无需修改这两个文件。
- **数据库迁移**统一提交到 [src/lakebase/migrations/](src/lakebase/migrations/README.md)。Inbox 和 Outbox 分别维护各自的表结构，LakeBase 负责公共对象、身份策略和迁移执行器。每次变更新增独立文件，随对应业务改动一起提交。

## 模块协作

| 环节 | 分工方式 |
| --- | --- |
| 入站与领取 | 所有事件（含 Timer 到期）经 Handler 使用 `InboxWriter` 落库并通过 `Wake` 提示 Worker。Worker 使用 `InboxConsumer` 领取，丢失唤醒时补拉 |
| 执行 | Worker 根据 Inbox 事件选择会话、合并任务，通过 `InvokeAgent` 调用 Adapter 的 `/invocations` |
| 结算 | 模型运行期间不持有数据库事务。Worker 结算时先验证租约，使用同一事务实例完成异步结果入队和 Inbox 回写。实时帧直达或静默结束时避免重复入队 |
| 投递与回复 | 写入方选择目标，Dispatcher 按每 Agent 串行保序投递，不同 Agent 并行，按[队列约束](docs/contracts/inbox-outbox.md)处理重试与死信。投递后登记锚点，回调经 Handler 反查，审批答复作为 `ApprovalReply` 重新入队 |
| 日志与记忆 | `session_log` 维护可恢复的原始记录，`memory` 从记录中提取跨会话信息 |

## DSH 插件与服务接口

三个工具计划在 [Adapter 插件目录](../deepseek-harness-adapter/plugins/) 下用 TypeScript 实现为 Cordis 原生插件。插件注册、参数校验、宿主上下文获取和插件测试由 Adapter 仓库维护。常驻 profile 和任务边界的权限刷新沿用 Adapter 的装配机制。`always_on_agent/` 目录仅维护 Rust 工程。

| 工具 | Adapter 侧计划 | Rust 侧职责 |
| --- | --- | --- |
| `send` | 从可信上下文取得 Agent 和会话，通过受限的通知写入接口提交消息 | 服务端校验身份和投递目标，按稳定消息 ID 去重后写入 Outbox，由 Dispatcher 投递 |
| `follow-up` | 调用 Timer REST API，按 `after` 或 `at` 注册一次性任务 | 到期事件以 `FollowUpFire` 进入 Inbox，由 Worker 开新会话处理 |
| `schedule` | 调用 Timer REST API，按 cron 和时区注册周期任务 | 每次到期以 `ScheduleFire` 进入 Inbox，由 Worker 开新会话处理 |

[NotificationWriter](src/outbox/mod.rs) 是 Rust 服务内部的写入接口。供 `send` 跨进程调用的 HTTP 接口仍需设计和实现。

## 部署方案

每个 Agent 独享入站执行和出站投递两个常驻沙箱，两个程序都只处理当前绑定的 Agent。

`src/bin/` 下的两个入口后续负责加载配置、注入依赖和协调启停。业务逻辑与模块测试在对应的模块目录维护。入口通过 `always_on_agent::` 引用 [src/lib.rs](src/lib.rs) 导出的模块，例如 `always_on_agent::worker`。

| 运行位置 | 部署组合 | 运行职责 |
| --- | --- | --- |
| 入站与执行常驻沙箱 | `agent-runtime` 装配 `api_handler` 和 `worker` | 同一进程内接收入站请求、落库、唤醒、拉取和调用 DSH。Worker 按 Agent 单活，按会话合并，审批挂起时释放执行位 |
| 出站投递常驻沙箱 | `dispatcher` 装配出站投递模块 | 独立拉取 Outbox，按每 Agent 串行投递、退避重试、登记回链和处理死信 |
| 每个 Agent 的 DSH 运行环境 | Adapter + DSH 子进程 + 原生插件 | 由 Adapter 侧装配常驻配置和工具，按任务边界刷新权限 |

## 编译与打包

Cargo 自动识别 `src/bin/` 下的两个入口。从仓库根目录进入 `always_on_agent/`，一次构建两个 Release 程序。后续 Cargo 命令均在该目录执行。

```sh
cd always_on_agent
cargo build --release --locked --bins
```

也可以按程序名分别构建。

```sh
cargo build --release --locked --bin agent-runtime
cargo build --release --locked --bin dispatcher
```

使用默认输出目录并在目标平台本机构建时，产物如下。

| 程序 | Linux | Windows |
| --- | --- | --- |
| 入站与执行 | `target/release/agent-runtime` | `target/release/agent-runtime.exe` |
| 出站投递 | `target/release/dispatcher` | `target/release/dispatcher.exe` |

两个镜像分别打包对应的程序和运行依赖。部署到 Linux 沙箱时，使用匹配目标操作系统和 CPU 架构的 Linux 产物。当前入口运行后退出，不能用作常驻服务的就绪检查。

## 本地开发

使用支持 Rust 2024 Edition 的稳定工具链。当前包只依赖标准库。在 `always_on_agent/` 目录执行以下检查。

```sh
cargo run --locked --bin agent-runtime
cargo run --locked --bin dispatcher
cargo check --all-targets --locked
cargo test --locked
cargo fmt -- --check
cargo clippy --all-targets --locked -- -D warnings
```

只运行某个模块的测试时，使用模块路径过滤。Cargo 会编译整个库的测试目标，仅运行匹配的用例。

```sh
cargo test --lib inbox::tests::
cargo test --lib worker::tests::
cargo test --lib api_handler::tests::
```

当前测试覆盖六类事件的会话路由、接口和数据类型约定，部分使用测试替身。真实数据库事务、租约过期、跨进程恢复和 Adapter 对接仍需集成测试。
