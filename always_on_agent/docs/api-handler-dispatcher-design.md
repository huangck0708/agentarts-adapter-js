# 常驻智能体 API Handler 与 Dispatcher 详细设计

[文档导航](README.md) · [决策记录](decisions/decision-records.md) · [外部依赖](decisions/external-dependencies.md) · [验收用例](acceptance-tests.md)

## 1. 要交付的行为

用户在 Colink 提交长任务，最初的请求只等待可靠入队。数小时后，结果、通知或审批问题通过独立的投递路径送回原目标。定时任务到期时使用新执行会话，消息仍送到注册时的聊天目标。用户引用历史消息或点击审批卡后，平台校验回复关联和权限，再通过 Inbox 继续执行。

| 批次 | 业务范围 | 验收条件 |
| --- | --- | --- |
| 一 | 异步长任务、一次性提醒、文本及线程回复、长报告摘要加受控链接 | 验证入队、去重、原目标投递、重试、重启恢复和 ACK 延迟 |
| 二 | 周期任务、过程通知、用户引用回复、交互审批卡 | 增加周期补投、会话冲突、目标内优先级和审批并发验收 |

本期仅接 Colink。同步 AG-UI / SSE、长连接管理、同步与异步分流、通用 Webhook 和其他投递渠道均在范围外。预留的 `Trigger` 类型不对外开放。设计文档与 JSON 样例可以先行评审，真实链路的完成情况由验收证据决定。

## 2. 每个 Agent 的部署边界

```mermaid
flowchart TB
  IM["Colink 开放平台"] --> CG["Channel Gateway"]
  CG --> GW["Agent Gateway"]
  subgraph A["每个 Agent 独享"]
    subgraph S1["沙箱 1 · agent-runtime"]
      H["API Handler"] -.->|唤醒提示| W["Worker"]
    end
    subgraph S2["沙箱 2 · dispatcher"]
      D["Dispatcher"] --> C["Colink Connector"]
    end
    R["Managed Agent / DSH"]
    S["Sender 与定时插件"]
    R --> S
  end
  GW --> H
  T["Timer"] -->|到期事件| H
  H -->|唯一事件写入口| I[("Inbox")]
  I --> W
  W -->|执行| R
  W -->|Final 或 Question| O[("Outbox")]
  S -->|主动通知| O
  S -->|注册任务| T
  O --> D
  C -->|平台出口注入凭证| IM
  D --> L[("Ledger")]
  D --> M[("Correlation")]
  H -->|反查| M
```

两个进程启动时均绑定唯一的租户与 Agent。路由、存储和审计均校验该范围，不能依据请求体切换实例。共享 LakeBase 只承载隔离后的逻辑分区。入口与出站沙箱不依赖共享本地磁盘。Correlation 与 Ledger 暂用共享 Agent Bucket，验证不通过则切换 LakeBase。

| 模块 | 负责 | 协作接口 |
| --- | --- | --- |
| Channel Gateway / Agent Gateway | 机器人注册、长连接、解包、分流、用户身份与普通会话分配 | 将可信事件转发给绑定的 Handler，处理 ACK、冲突及重投 |
| API Handler | 认证与授权、归一化、回链、可靠入队、快速 ACK、唤醒 | `InboxWriter`、`CorrelationReader`、`Wake` |
| Worker / LakeBase | 单活消费、合并、执行、租约和短事务，连接与公共迁移 | `InboxConsumer`、`InvokeAgent`、`OutboxWriter` |
| Inbox / Outbox | 表与索引、事件唯一性、领取与状态迁移 | 为 Handler、Worker、Sender 和 Dispatcher 提供原子操作 |
| DSH / Sender / 定时插件 | 运行上下文、主动通知、定时注册 | 受限通知写入、可信目标继承。Sender 的跨进程协议由其负责方对齐 |
| Timer | 注册、计划时刻、独立触发记录、补投 | 只经 Handler 入队，按 202 确认受理 |
| Dispatcher / Connector | 按目标领取、调用平台、重试、死信及回写 | `OutboxConsumer`、`Connector`、`Ledger`、`CorrelationWriter` |
| 回链与投递记录 | 由收发组件维护者负责接口、实现、存储适配和恢复 | 两个进程共享回复映射，Dispatcher 持久化投递进展 |

## 3. 异步长任务与审批续办

```mermaid
sequenceDiagram
  participant G as Agent Gateway
  participant H as API Handler
  participant I as Inbox
  participant W as Worker
  participant A as Managed Agent
  participant O as Outbox
  participant D as Dispatcher
  participant P as Colink
  G->>H: 提交事件和可信用户会话
  H->>I: 原子去重并提交
  I-->>H: Accepted 或 Duplicate
  H-->>G: 202 + event_id + duplicate
  H-->>W: 提示从 Inbox 领取
  W->>I: 领取并取得租约
  W->>A: 调用 Adapter 的 invocations
  opt 运行中主动通知
    A->>O: Sender 受限写入
  end
  A-->>W: Final / Question / Silent
  W->>O: 结算事务按需入队
  W->>I: 同一事务完成输入事件
  D->>O: 领取符合顺序和依赖的消息
  D->>P: 按可信目标投递
  P-->>D: 平台回执
  D->>D: 持久化回执并登记回链
  D->>O: 校验租约并确认完成
  opt 用户回复或审批
    G->>H: 可信操作人和原消息或卡片引用
    H->>H: 查关联，校验权限和会话
    H->>I: 生成新的回复事件
  end
```

**三个独立的完成点**分别是 Handler 确认 Inbox 持久化、Worker 结算本轮任务、Dispatcher 取得并保存平台发送回执。202 不能表述为任务成功、定时器已注册或用户已读。Sender 写入过程通知成功也只代表 Outbox 已受理。

普通 @ 和普通用户消息使用 Gateway 分配的可信 `session_id`。显式引用先按消息 ID 精确反查，线程只在关联唯一时回退。网关会话与反查会话冲突且无可信跨会话授权时返回 409，不续跑。群成员是否共享上下文由 Gateway 决定。审批关联到具体挂起调用，操作权限独立校验。

## 4. 一次性和周期性定时任务

```mermaid
sequenceDiagram
  participant P as 定时插件
  participant T as Timer
  participant H as API Handler
  participant I as Inbox
  participant W as Worker
  participant D as Dispatcher
  P->>T: 注册时间规则、回调及可信目标
  T-->>P: 注册结果和稳定任务 ID
  opt 用户明确要求设置且注册成功
    P-->>W: 返回生效时间、时区及注册结果
    W-->>D: 经 Outbox 发送一次确认
  end
  loop 每个独立计划时刻
    T->>T: 持久化本次触发，周期任务推进下一次
    T->>H: 到期事件，无执行 session_id
    H->>I: 原子去重入队
    alt 受理回执可达
      H-->>T: 202，首次与重复均有效
      T->>T: 将本次触发标记为已受理
    else 未收到确定受理结果
      T->>H: 用相同事件 ID 和业务内容补投
    end
    I-->>W: 到期事件优先领取
    W->>W: 新建执行会话并执行
    W-->>D: 经 Outbox 投递到注册时的目标
  end
```

所有到期事件都经过 API Handler。即使 Timer 有数据库访问能力，也不直接写 Inbox 或启动 run。高优先级只改变待领取顺序，不抢占运行中的任务。一次性注册 ID 和周期任务的计划时刻分别决定去重身份。具体见 [Timer 契约](contracts/timer-integration.md)。

## 5. Handler 请求处理

1. 对请求大小、内容类型和服务负载设限。验证实际调用方、时效、可信租户和绑定 Agent，限制调用方可提交的事件类型。未授权调用不得探测事件是否已存在。
2. 按来源适配数据，分离用户输入与平台控制字段。普通会话必填，定时触发禁止携带执行会话。只共享路由所需字段，扩展字段由各模块维护。
3. 区分新请求与已提交重放。已验证同一授权范围的精确重复可返回原受理结果。新回复须完成回链和授权校验。审批按挂起调用另设一次性决定约束。
4. 在短事务内按来源作用域原子入队。相同键不同业务内容或目标返回 409。存储无法确认返回 503，由上游按原事件 ID 重试。
5. 提交后生成 202 并非阻塞唤醒 Worker。响应写回或通知失败都不能撤销已提交事件。Worker 启动及运行时补拉，依据持久化状态判重。

详见 [HTTP 与错误处理](contracts/event.md)、[权限和投递信息](contracts/delivery-context.md)、[队列原子边界](contracts/inbox-outbox.md)。

## 6. Dispatcher 调度与恢复

每个实例只查询自己的 Agent。启动时立即查询，有到期且可执行的消息则继续领取，空闲查询间隔逐步增加至 5 秒并随机错峰。可用并发槽已满时先等待释放。已知下一条重试时间时可以提前安排查询，但不允许早于重试时刻发送。

同一 IM 目的地共享顺序，跨目的地有界并发。只有明确标为紧急且独立的提醒或审批卡可以越过正在退避的普通消息。正在发送、结果未知和依赖未满足均不适用该例外。Dispatcher 不解析正文推断优先级，不聚合多条通知。详见 [选取算法和算例](contracts/inbox-outbox.md)。

| 故障位置 | 恢复动作 |
| --- | --- |
| 消息已领取，尚未开始外部发送 | 租约过期后重新领取，先查 Ledger |
| 已记录发送意图，但进程在回执落地前退出 | 按可能已发送处理，查询或使用有效的平台幂等机制。都不可用则待核对 |
| 记录了平台回执，但回链登记失败 | 从 Ledger 取回回执，只补登记，不重复发送 |
| 回链已登记，Outbox 完成回写失败 | 幂等重放登记，校验新租约后完成回写 |
| 存储断连或条件写失败 | 无法确定发送资格时不发起新请求，恢复后重新核对 |
| 前序依赖永久失败 | 阻止依赖消息自动投递，记录依赖失败并告警，独立目标继续运行 |

见 [投递与回链状态机](contracts/colink-integration.md)。本设计不能在缺少平台协作的情况下保证外部消息严格只发送一次。

## 7. Rust 模块与运行方式

当前为 Rust 2024 单包双程序。下表列出实现时要补齐的内容。`Cargo.toml` 和 `Cargo.lock` 位于 `always_on_agent/`，本次设计没有新增运行依赖。

| 模块入口 | 建议实施切分 | 需要补齐的接口能力 |
| --- | --- | --- |
| [api_handler](../src/api_handler/mod.rs) | `server`、`auth`、`sources`、`normalize`、`response` | 接入 Axum，保留 `ApiHandler::handle` 和 `Wake` 的语义，映射冲突与重试错误 |
| [inbox](../src/inbox/mod.rs) | 事件模型、来源唯一键、审批唯一键、租约 | 兼容 `Accepted / Duplicate`，错误类型增加内容冲突，持久化授权结果所需关联 |
| [worker](../src/worker/invocations.rs) | 合并、会话选择、调用与事务结算 | `RunOutcome::Question` 关联授权审批人和有效期，调用上下文保留可信目标 |
| [outbox](../src/outbox/mod.rs) | 业务消息、领取策略、租约和重试 | 补齐路由、优先级、依赖、续租、未知结果及对账状态 |
| [dispatcher](../src/dispatcher/mod.rs) | `poller`、`scheduler`、`connectors/colink`、`retry`、`ledger` | `Receipt` 支持精确锚点和回执恢复，Ledger 增加发送前状态和条件更新 |
| [correlation](../src/correlation/mod.rs) | 反查、精确锚点、线程索引、存储适配 | 复用 `Anchor`、`ReplyTarget`，补充范围、到期、授权与歧义结果 |

两个入口独立加载配置，公共类型由数据所属模块维护，只有确实共享的基础类型才提取。Tokio 负责运行时和通知，Axum 接收入站，Reqwest 调用渠道，Serde 与 serde_json 转换报文，tracing 采集事件，thiserror 定义模块错误。数据库驱动由 LakeBase 模块统一选择。接口变更先补兼容入口和测试，再迁移调用方。

| 配置组 | agent-runtime | dispatcher |
| --- | --- | --- |
| 实例身份 | 租户、唯一 Agent、允许来源、可信身份适配器 | 租户、唯一 Agent、渠道配置和出口代理引用 |
| 依赖 | Inbox、Worker、回链读取 | Outbox、回链写入、Ledger、Colink |
| 运行参数 | 监听地址、请求大小、并发、时效、响应预算、补拉周期 | 空闲 1～5 秒、并发上限、请求超时、租约和续租、退避 10/30/60 秒 |
| 观测 | 环境、日志级别、追踪出口、受理指标 | 同左，增加投递、积压与对账指标 |

默认配置可由环境变量覆盖。身份、存储和可信来源配置缺失时禁止进入就绪状态。超时、并发、租约和补拉周期的具体值需在实际负载下验证。建议提供独立存活和就绪检查，存储暂不可用时摘除就绪，不能让探针产生业务消息。退出时停止新受理或领取，限时完成已开始的短事务和回执保存，剩余工作依靠租约恢复。

### 实现时的接口评审清单

以下为便于并行开发的签名草案，省略异步、泛型和生命周期。现有方法沿用各模块的关联错误类型和 `Future + Send` 约定。新增操作名可以随实现调整，关键是保留可区分的结果及其原子边界。

| 组合 | 调用语义 | 契约测试应能区分 |
| --- | --- | --- |
| Handler → Inbox | `enqueue(event) -> Result<EnqueueResult, Error>` | 已提交、重复、同键冲突、状态未知 |
| Handler → Worker | `wake(agent_id) -> Result<(), Error>` | 通知成功、通道已满、通道断开。通知结果不影响已提交事件 |
| Handler → Correlation | `lookup(anchor) -> Result<Option<ReplyTarget>, Error>` | 唯一、未命中、歧义、过期、暂不可用。授权资料独立校验 |
| Dispatcher → Outbox | `claim_next(agent_id) -> Result<Option<Delivery>, Error>`，新增 `renew(delivery)` | 当前无可发消息、已领取、租约失效、存储异常 |
| Dispatcher → Ledger | 建议 `begin_attempt(key, version)`、`save_receipt(key, version, receipt)`、`mark_unknown(key, version)` | 版本冲突、已有成功回执、核对中、允许新尝试 |
| Dispatcher → Connector | `deliver(message) -> Result<Receipt, Error>`，按能力提供 `query(message_id)` | 已发、明确未发、永久失败、结果未知 |
| Dispatcher → Correlation | `register(anchor, target) -> Result<(), Error>` | 首次、相同映射重放、冲突、存储失败 |
| Dispatcher → Outbox | `mark_delivered(delivery)`、`retry(delivery, retry_at)`、`mark_dead(delivery, reason)`，新增待核对操作 | 所有更新必须验证租约，过期更新不能改变状态 |

## 8. 观测、交付和演进

以 `trace_id` 关联受理、入队、领取、执行和投递。长周期触发可以新建追踪并保存因果引用，业务 ID 不依赖 trace。监控维度采用事件类型、渠道和有限枚举的结果类别，避免把用户或消息 ID 当作指标标签。授权审计保留必要的操作人引用、调用、判定、时间及原因。默认不记录原始请求、正文、凭证、受控链接或审批敏感内容。

建议以能独立验证的改动拆分后续 PR，允许 Handler 和 Dispatcher 在队列接口确定后并行开发。

| 顺序 | 主要工作 | 可验证结果 |
| --- | --- | --- |
| 1 | 类型兼容、队列原子性和共享样例 | Inbox 能区分重复与冲突，Outbox 可按目标领取，旧调用方仍能构建 |
| 2a | Handler、可信身份适配、Worker 通知 | 模拟入口能稳定受理，覆盖 T01～T07 的入站场景 |
| 2b | Dispatcher、Ledger 和回链存储适配 | 覆盖 T12～T19 的调度和崩溃窗口，确认存储选型 |
| 3 | Colink 文本与一次性定时联调 | 第一批真实链路及 ACK 压测，长报告链接权限验证 |
| 4 | 周期、Sender 通知、审批及回复 | 第二批联调及第一批回归，验证重放和权限隔离 |

模拟验证、实际接口确认、业务验收分别记录，见 [分批验收](acceptance-tests.md)。
