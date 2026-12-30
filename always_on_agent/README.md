# 常驻 Agent · Always-on Agent

Colink 异步长任务和定时触发可按[双进程本地联调指南](docs/local-mock.md)运行。另见[详细设计、跨模块契约、样例和验收计划](docs/README.md)与[外部联调清单](docs/decisions/external-dependencies.md)。

项目使用单个 Rust 包 `always-on-agent`。本目录的 [Cargo.toml](Cargo.toml) 统一管理依赖，[src/lib.rs](src/lib.rs) 声明业务模块、共享类型和本地替身。

同一个包构建两个常驻程序。[`agent-runtime`](src/bin/agent-runtime.rs) 运行 HTTP Handler 和模拟 Worker，[`dispatcher`](src/bin/dispatcher.rs) 运行投递、回链和恢复逻辑。两个入口要求显式配置 `AOA_MOCK_DIR`，仅供本机模拟。真实身份、数据库、共享存储和渠道仍待联调。

可靠异步链路的接口位于 [async_delivery](src/async_delivery/mod.rs)。已合入的队列、事务访问层和 Worker 继续保留各自接口。当前适配验证、启动限制和后续 PR 复验条件见[交接清单](docs/team-integration.md)。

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
├── docs/                        设计、契约、样例和联调说明
├── tests/                       HTTP、持久化和双进程集成测试
└── src/
    ├── lib.rs                   顶层模块声明
    ├── bucket.rs                版本条件读写接口
    ├── delivery.rs              实例和 IM 目标字段
    ├── async_delivery/          可靠交付契约和跨模块适配
    ├── mock/                    本地文件存储及协作模块替身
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
- **跨模块调用**通过公开接口，例如异步执行替身使用 `use crate::async_delivery::inbox::InboxConsumer;`。实现细节默认私有。[公共接口与装配](docs/api-handler-dispatcher-design.md#公共接口定版)随代码、契约和测试一起更新。
- **模块测试**在 `mod.rs` 中通过 `#[cfg(test)] mod tests;` 加载。测试替身由调用方在自己的 `tests.rs` 中维护。用例增多时可将该文件拆成 `tests/mod.rs` 和多个用例文件。
- **依赖变更**集中修改根 `Cargo.toml`，需要时一并提交 `Cargo.lock`。普通模块内改动无需修改这两个文件。
- **数据库迁移**统一提交到 [src/lakebase/migrations/](src/lakebase/migrations/README.md)。Inbox 和 Outbox 分别维护各自的表结构，LakeBase 负责公共对象、身份策略和迁移执行器。每次变更新增独立文件，随对应业务改动一起提交。

## 模块协作

下表描述 J 组确认的可靠交付要求。当前由本地执行替身验证。已合入的 #59 按 Agent 串行，#60 单条同步调用且不承担异步结算。

| 环节 | 分工方式 |
| --- | --- |
| 入站与领取 | 所有事件（含 Timer 到期）经 Handler 使用 `InboxWriter` 落库并通过 `Wake` 提示 Worker。Worker 使用 `InboxConsumer` 领取，丢失唤醒时补拉 |
| 执行 | Worker 根据 Inbox 事件选择会话、合并任务，通过 `InvokeAgent` 调用 Adapter 的 `/invocations` |
| 结算 | 模型运行期间不持有数据库事务。Worker 结算时先验证租约，再以单条条件 UPDATE 完成 Inbox；提交结果未知时按稳定 ID 与租约围栏核对。与 Outbox 的跨表结算需 Data API 单请求多语句事务，当前客户端尚未接入。实时帧直达或静默结束时避免重复入队 |
| 投递与回复 | 写入方选择目标，Dispatcher 按 IM 目标保序，不同目标可并行，按[队列约束](docs/contracts/inbox-outbox.md)处理重试与死信。投递后登记锚点，回调经 Handler 反查，审批答复作为 `ApprovalReply` 重新入队 |
| 日志与记忆 | `session_log` 维护可恢复的原始记录，`memory` 从记录中提取跨会话信息 |

## DSH 插件与服务接口

三个工具计划在 [Adapter 插件目录](../deepseek-harness-adapter/plugins/) 下用 TypeScript 实现为 Cordis 原生插件。插件注册、参数校验、宿主上下文获取和插件测试由 Adapter 仓库维护。常驻 profile 和任务边界的权限刷新沿用 Adapter 的装配机制。`always_on_agent/` 目录仅维护 Rust 工程。

| 工具 | Adapter 侧计划 | Rust 侧职责 |
| --- | --- | --- |
| `send` | 从可信上下文取得 Agent 和会话，通过受限的通知写入接口提交消息 | 服务端校验身份和投递目标，按稳定消息 ID 去重后写入 Outbox，由 Dispatcher 投递 |
| `follow-up` | 调用 Timer REST API，按 `after` 或 `at` 注册一次性任务 | 到期事件以 `FollowUpFire` 进入 Inbox，由 Worker 开新会话处理 |
| `schedule` | 调用 Timer REST API，按 cron 和时区注册周期任务 | 每次到期以 `ScheduleFire` 进入 Inbox，由 Worker 开新会话处理 |

[NotificationWriter](src/async_delivery/outbox/writers.rs) 是 Rust 服务内部的写入接口。供 `send` 跨进程调用的 HTTP 接口仍需设计和实现。

## 部署方案

每个 Agent 独享入站执行和出站投递两个常驻沙箱，两个程序都只处理当前绑定的 Agent。

`src/bin/` 下的两个入口负责加载配置、注入依赖和协调启停。以下为目标部署分工。入口通过 `always_on_agent::` 引用 [src/lib.rs](src/lib.rs) 导出的模块。

| 运行位置 | 部署组合 | 运行职责 |
| --- | --- | --- |
| 入站与执行常驻沙箱 | `agent-runtime` 装配 `api_handler` 和 `worker` | 同一进程内接收入站请求、落库、唤醒、拉取和调用 DSH。Worker 按 Agent 单活，按会话合并，审批挂起时释放执行位 |
| 出站投递常驻沙箱 | `dispatcher` 装配出站投递模块 | 独立拉取 Outbox，按目标保序投递、退避重试、登记回链和处理死信 |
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

两个镜像分别打包对应的程序和运行依赖。部署到 Linux 沙箱前需要替换本地依赖，并在匹配目标系统和 CPU 架构的环境中重新构建和验证。

## 本地开发

使用支持 Rust 2024 Edition 和标准库文件锁的稳定工具链。先按[本地指南](docs/local-mock.md)配置并启动两个程序，或在 `always_on_agent/` 直接执行以下检查。

```sh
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

使用 `cargo test --locked --test flows` 运行[集成测试](tests/flows.rs)。测试自行创建临时目录、启动回环 HTTP 服务并清理子进程。真实数据库、平台服务、跨沙箱恢复和 ACK 压测需另行验证。
