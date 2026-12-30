# Worker、Managed Agent 与 Sender 的交接

[返回设计](../api-handler-dispatcher-design.md) · [队列](inbox-outbox.md) · [定时插件](timer-integration.md)

## 唤醒与执行

[agent-runtime](../../src/bin/agent-runtime.rs) 负责装配 Handler 与 Worker。HTTP 处理和消费使用独立的 Tokio 任务及并发预算。Handler 在提交后通过 `Wake` 提示唯一绑定的 Agent，允许合并重复提示。Worker 启动、接到通知及定时补拉时都从表领取，不以收到通知次数决定 run 数。一个 Agent 只有一个有效消费所有者。

| 输入 | Worker 行为 | 不允许 |
| --- | --- | --- |
| 普通消息、@ | 使用网关提供的逻辑会话，按平台会话状态首次创建或恢复 | 由 Handler 根据群或用户自行推导新的平台会话 |
| 引用回复 | 使用通过回链校验的同一会话和已授权内容 | 根据群内最新任务猜测会话 |
| 审批答复 | 单独恢复挂起的 `session_id + call_id`，注入已验证的决定 | 与普通消息合并，或由一条普通消息推断同意 |
| 两类到期事件 | 待领取时优先，每个事件独立新建执行会话，同时保留原 IM 目标 | 恢复注册时执行会话、将两次到期合并、抢占在途运行 |

合并只适用于连续、兼容的普通或 @ 事件，要求同一租户、Agent、执行会话、有效用户身份与投递目标。不同权限范围、来源、回复关联或线程分开。保留所有输入 ID 和顺序。重放时恢复原批次与逻辑输出身份，避免因批次重排导致重复通知。

## 运行上下文与结果归属

Worker 解析可信身份与目标，将必要字段作为宿主上下文传给 Adapter 和插件，用户文本不能覆盖。调用执行端 `/invocations` 时不复用 Handler 的事件协议。执行期间续租，不持有数据库长事务。

| 生产者 | 何时写入 | 目标与去重 |
| --- | --- | --- |
| Worker / `Final` | 最终结果需要异步回复时，在结算事务中写 Outbox | `im_message`，按运行及逻辑输出稳定标识。长报告输出摘要与受控产物引用 |
| Worker / `Question` | 挂起时写审批卡并完成本次入站结算，释放执行位 | `im_card`，携带本次调用 ID、授权审批人、截止时间、可信目标和回调关联 |
| Worker / `Silent` | 只结算 Inbox | 无需回复，也不产生空文本 |
| Sender / `send` | 执行中主动通知，经服务端校验后调用 `NotificationWriter` | 自有的稳定消息 ID，每条通知独立发送，不能再次发送同一最终结果或审批卡 |

一次输出一个 `message_id`，例如由持久化运行标识、输出种类和稳定输出序号组成。重放同一条必须复用，新增输出不得与前一条共用。审批卡重试保持相同 `call_id` 与回调关联。[`RunOutcome::Question`](../../src/async_delivery/worker/invocations.rs) 携带会话、调用、问题及可信 `ApprovalPolicy`，包含 `policy_version`、授权人和截止时间。Worker 通过 `WorkerContent::Approval` 写入调用与策略，再写入 Outbox 并在同一条记录上登记挂起状态；两处写入当前分步提交，靠稳定 ID 与唯一约束收敛。审批策略更新必须递增版本。审批人和有效期不得从模型输出自由解析。

定时提醒和审批卡可由写入方显式标为紧急，同时声明前置依赖或明确独立。只有 [领取规则](inbox-outbox.md) 允许时才可越过退避中的普通消息。紧急标识不能由外部用户随意设置。

## 结算及恢复

[WorkerDependencies](../../src/async_delivery/worker/mod.rs) 要求数据库、收件与发件组件关联同一存储通道类型；类型相同不提供事务保证。领取的 `Claim.source_keys` 和 `events` 逐项对应，重领不变。可信执行侧为每次定时到期分配并持久化 `Claim.execution_session_id`，重领仅更换 `lease_id`。定时事件本身不携带执行会话。参见[本地结算](../../src/mock/worker.rs)与[队列替身](../../src/mock/queues/transaction.rs)。模拟器每次只处理一条事件，合并和真实执行留给 Worker。

Worker 先验证领取租约，再幂等写出本轮异步结果，最后完成本轮所有输入。Data API 上当前这是独立语句，任一步失败不回滚已生效写入；提交结果未知时按持久化终态和输出 ID 核对，重领依据持久化终态和输出 ID 判重。Sender 的过程通知可在完成前发出。宿主传递当前 `Claim.lease_id`、对应的 `source_key` 和执行会话，模型不可指定这些字段。旧租约只能幂等重放已经写入的相同通知。审批挂起上下文需要先持久化可恢复的调用，最终回调到达时再恢复，等待用户期间不占 Worker 执行位。

`settle` 在实例校验通过后按写入结果释放执行位。写入前出现明确未生效的临时故障时，调用 `InboxConsumer::fail` 记录 10 秒后的 `RetryAt`，其他事件可以先执行。非法输出、业务冲突及不完整结算记录终止原因。失租不回写，写入响应未知必须返回 `CommitUnknown` 并核对持久化状态，不能当作普通存储故障重试。若失败标记本身无法写入，仍需依靠租约过期回收能力。

Sender 及插件由 DSH 集成模块负责。跨进程通知入口需对齐鉴权、上下文绑定、稳定 ID、受理回执及重投规则。当前 Rust `NotificationWriter` 是服务内部接口，本设计未给 API Handler 新增一条公开的 Sender 路由。

## 已合入版本的交接

[详细复验条件](../team-integration.md)单独维护。可靠执行契约的 `InvokeAgent::invoke` 接收完整 Claim，以稳定来源键区分不同注册域的同号任务。执行服务负责新会话分配，审批恢复保留原始调用关联。结算路径通过 `WorkerDependencies::settle` 执行，数据库、收件和发件可以是不同类型，必须绑定同一实例与同一存储通道；顺序为先入队输出、再完成输入，当前不提供跨语句原子性；跨表原子结算待接入 Data API 单请求多语句事务。当前 #60 的单事件调用保持原接口，暂不用于可靠交付。
