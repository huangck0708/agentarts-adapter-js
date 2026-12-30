# Inbox、Outbox 与写入契约

[返回设计](../api-handler-dispatcher-design.md) · [Worker](worker-integration.md) · [投递恢复](colink-integration.md)

## 1. 入站与重复判定

[InboxWriter](../../src/async_delivery/inbox.rs) 的两个方法共用 `SourceRecord`。Handler 每次先验证来源、身份、租户、Agent 和可信会话，再调用 `lookup(&source)`。仅已提交且可信主体、会话与业务指纹匹配才返回 `Ok(true)`。此时直接返回重复 202，无需按当前线程重新选择会话。无记录返回 `Ok(false)`，再为新事件解析关联。身份不符返回 403，可信会话或内容冲突返回 409，存储不可确认返回 503。

`enqueue(Admission)` 是持久化边界。返回 `Accepted` 时必须已经提交，返回 `Duplicate` 时必须能确认相同业务事件已提交。内容冲突与存储错误必须可区分。队列不能依赖单实例内存去重。

| 写入路径 | 写入时必须完成 | 写入后动作 |
| --- | --- | --- |
| 新事件 | 校验来源唯一性，保存语义比对依据、事件与序号 | 写入成功后 ACK，非阻塞唤醒 |
| 已受理事件 | 在相同授权范围验证业务内容及目标，区分重复与冲突 | 同内容 202，不再投放新任务。冲突 409 |
| 审批答复 | 核对来源与挂起调用，按来源唯一键写入 Inbox 事件；调用级唯一决定由消费方校验 | 决定和挂起调用对应关系可从消费记录重建 |
| Worker 结算 | 校验处理租约，先写出站消息与挂起调用/策略，再完成 Inbox | 完成后才释放处理状态，不等待外部投递 |

来源键与字段见 [事件契约](event.md)。事件状态为 `pending → processing → done / failed`。处理租约过期后可再次领取。完成和失败回写必须拒绝过期持有者。不可在数据库写入中等待模型或 Colink 网络调用。

### 审批决定的唯一性

挂起调用及其唯一决定由消费方维护（Handler 的挂起状态与消费记录）；Inbox 不为 `approval_reply` 建 `call_id` 唯一约束，只按来源唯一键去重。每个回调事件因此独立入队，同一调用的第二次回调（即使 callback event ID 不同）也会成为新事件；Handler 在接受决定前核对挂起状态、授权人、有效期和实际操作人，保证每个待决调用至多一个有效决定。回调 ID 仅作为来源重放依据。

1. Worker 结算时写入执行会话、调用、目标范围、回调锚点、授权人、截止时间和正整数 `policy_version`。Handler 核验卡片映射的可信操作人，写入前 Inbox 复核策略版本、目标、锚点与操作人。查找已写入的相同决定时仍须核对调用方、目标和授权范围，不得向无权用户泄露记录。
2. 新决定须在有效挂起状态下接受。并发首次请求由消费方的条件写收敛为只有一个成功。同一来源键、同决定的重投由 Inbox 返回 `Duplicate`；不同 callback ID 的同决定重投由消费方识别为重复消费，不新增任务。相反决定返回 409，拒绝越权、过期或已撤销的首次决定。
3. Inbox 写入失败整体回滚，唯一键冲突由数据库裁决。消费方接受决定与其消费记录应在同一可信存储中收敛。Mock 在挂起调用上保存首次决定、操作人、来源键及对应锚点，作为消费记录。即使响应丢失或未更新回链缓存，已写入决定仍可判重。任何情况下都不能先在 Bucket 永久消费锚点，再尝试写 Inbox。重复回调不能导致 Worker 再执行一次工具调用。

## 2. 出站消息与投递记录

[Message / Target / Delivery](../../src/async_delivery/outbox/mod.rs) 是消费侧类型。`ImRecord` 表示文档中的出站记录，写入方使用[分角色输入](../../src/async_delivery/outbox/writers.rs)。下表是逻辑语义，数据库物理列和索引由队列模块维护。

| 数据 | 要求 |
| --- | --- |
| `agent_id, session_id, message_id` | 租户和 Agent 内每个逻辑输出唯一。重放同一输出不得换 ID，相同 ID 不得改内容或改目标 |
| `target_channel, delivery_metadata` | 由写入类型映射到 `im_message` 或 `im_card`，传入 [可信投递字段](delivery-context.md)，不得由 Dispatcher 重算通知偏好 |
| `payload, kind` | 业务内容与业务种类分开。审批另有挂起调用、授权审批人、策略版本、有效期及回调关联 |
| `ordering_key, seq` | 按实际 IM 目标确定队列，目标内持久化单调序号。允许使用 Agent 全局序号后按目标过滤，不要求连续 |
| `priority, depends_on_message_id` | 默认 `normal`。只有受控写入方可声明 `urgent` 及前置依赖。首期依赖限同一目标更早的消息，禁止自引用和循环 |
| `status, lease.id, lease.generation, lease.expires_at` | 条件领取与续租，状态回写验证租户、Agent、消息、当前租约及有效期 |
| `attempt_count, next_retry_at, last_error` | 区分发送尝试和存储补写。退避时间绝对化并持久化，错误只记录脱敏类别 |
| `remote_id, receipt_ref` | 远端 ID 或 Ledger 回执引用，便于修复回链。实际字段随存储实现确定 |

Worker 调用 `OutboxWriter::enqueue(tx, WorkerOutput)`，由 `WorkerContent` 区分结果、提醒和审批卡。Sender 单独调用 `NotificationWriter::send(Notification)`，只传 `OutputContext` 和文本。两个入口按租户、Agent 和 `message_id` 共用唯一约束及 `Message::fingerprint`。执行会话、目标、种类、优先级、依赖和业务 JSON 参与比对，重试 trace 与 JSON 对象字段顺序不参与。错误区分 `Invalid`、`Conflict`、`Unavailable`。当前 Worker 结算只完成 Inbox（单条条件 UPDATE，单语句原子），Outbox 入队尚未接入；跨表结算需 Data API 单请求多语句事务，接入后二者须同批提交，任一步失败整体回滚。

| 记录的 `depends_on_message_id` | Rust 类型 | 越序资格 |
| --- | --- | --- |
| 缺失 | `Dependency::Unspecified` | 按普通顺序，即使写了 urgent |
| 显式 null | `Dependency::Independent` | 仅 urgent 提醒或审批卡 |
| 非空消息 ID | `Dependency::After(id)` | 限同目标更早的消息成功后，且当前是 urgent 提醒或审批卡 |

示例见 [普通结果](../examples/outbox-message.json)、[提醒](../examples/outbox-reminder.json)和[审批卡](../examples/outbox-card.json)。

## 3. 如何原子领取下一条

保留 `claim_next(agent_id)` 的调用范围，存储内部从该 Agent 的不同目标挑选可执行候选。候选筛选、取得租约和目标内互斥必须在同一次原子操作中成立，不能只读取后在进程内排序。当前持有的租约跨实例同样生效。

1. 每个目标按 `seq` 排列未终结记录。先排除有在途投递或结果未知、尚未完成核对的目标，不能让新发送越过这些记录。
2. 队首可执行时先领取队首。队首是明确失败且仍在退避的普通消息时，才考虑紧急例外。
3. 紧急候选限已标明优先级的定时提醒和审批卡，且其前置依赖已成功或明确无依赖。选择序号最小的合格紧急项，不得跨越更早的紧急项、在途项或结果未知项。无法证明独立时遵循默认顺序。
4. 不同目标可并行，在目标间公平轮转并限制总并发。允许某个目标的普通消息退避时继续处理其他目标。租约超时的同一记录先走恢复流程。
5. 前置依赖永久失败时，依赖消息标记失败并告警，不能把死信当作依赖成功。独立消息在阻塞项明确终结后继续。过期审批卡停止发送，保留原因。

**调度算例**中，目标 X 的 101 普通消息退避，102 普通消息就绪，103 是无依赖紧急提醒，104 是依赖 101 的紧急审批卡。可先发 103。101 成功后按 102、104 发送。若 101 结果未知则连 103 也等待核对。目标 Y 不受影响。

## 4. OutboxConsumer 租约和回写

| 操作 | 原子操作约束 |
| --- | --- |
| 领取 | `claim_next` 和 `claim_held` 原子递增同一消息的 `generation`，返回 `Delivery` 与新租约。首次代次为 1，重启不能重置 |
| 保持所有权 | `renew(&Delivery)` 按租约 ID、代次和存储端有效期条件续租，返回同一租约的新期限。发送前验证资格，续租失败停止新调用，过期实例不能覆盖新实例结果 |
| 已送达 | `mark_delivered` 需以已持久化回执及必要的回链登记为完成条件 |
| 退避 | `retry` 原子保存下一次允许时间、次数和脱敏原因。重试等待期间不占用工作线程或长期持有租约 |
| 未知 | `hold` 暂停，`claim_held` 按 ID 核对，带 `reconcile_only` 标记，禁止普通重试直接重发 |
| 终止 | `mark_dead` 记录永久错误或耗尽原因，释放租约，告警及归档。禁止直接删除故障依据 |

逻辑状态覆盖待领、持租约、等待重试、待核对、已完成和死信。持久化字段可与 Ledger 分工，但不能把尚未核对的外部发送当成新任务。详见 [Ledger 状态转换](colink-integration.md)。


## 5. 恢复、运维与定时失效反馈

[RecoveryQueue](../../src/async_delivery/outbox/recovery.rs) 扩展常驻调度所需的恢复操作。普通单次投递仍依赖 `OutboxConsumer`。数据库实现必须按同一目标互斥。

| 操作 | 必须满足的约束 |
| --- | --- |
| `renew` | 校验租约和期限，原子保存 `max(已记尝试数, delivery.attempt_count)`。发送意图登记后的最后一次续租完成前禁止外发 |
| `hold` | 记录原因、暂停时间及可能存在的成功回执备份。核对中断后只允许恢复核对，不能转普通首次发送 |
| `claim_due_held` | 优先原子领取最早到期的待核对项，并递增代次。未达到核对间隔时不领取 |
| `attention` | 只读列举待核对及死信。Mock 用 Agent 内全局递增序号分页，每页最多 100 条，返回 ID、状态、原因、时间和尝试数 |
| `pending_feedback`、`confirm_feedback` | 目标明确失效时将定时来源、反馈任务与死信一起写入。管理方按租户、Agent、消息 ID 幂等接收，确认后再移除待报记录 |

Mock 结算根据 `Claim.source_keys` 读取原始入站记录，取得触发事件 ID 和定时任务 ID，禁止使用模型自报的任务关联。绑定失效、路由撤销或平台明确返回目标已消失时，反馈通过独立任务补报，失败不重投原消息、不重复执行任务、不修改未来计划。详见 [Mock 队列恢复实现](../../src/mock/queues/recovery.rs)。

## 6. 接入与结算约束

[队列实现差异](../team-integration.md)需要逐项复验。可靠链路的 Inbox、Outbox、Ledger 和结算库实现 `InstanceBound`。在 lookup、领取和结算前核对完整实例，发现错配禁止触碰其他分区的记录。

- `SourceRecord` 保存实例及可信来源域导出的键。Sender 的 `Notification.source_key` 和 `Notification.lease_id` 由可信宿主从当前领取记录注入。新增通知在同一次条件写中核对来源、租约 ID 和有效期。重领后旧租约不能写入新通知。已受理的同来源、同 ID、同业务指纹通知可以幂等重放，租约不进入业务指纹。结算按原始记录核对租户、Agent、渠道、机器人、会话、线程、发起人和适用的执行会话。定时事件在首次领取时按稳定来源键持久化 `Claim.execution_session_id`，同一次到期重领复用。过程通知、审批卡和最终输出都要匹配该执行会话。审批答复从原挂起调用恢复定时来源。
- `ExecutionFailure::RetryAt` 以绝对时间重新放行。执行拒绝、非法输出和业务冲突持久化为终止失败并释放执行位。写入响应未知时不另写失败，重新读取持久化状态。程序只有在具备 `SettlementWrites` 的实现上才执行可靠结算。
- 目标内的完整候选交给 [eligible](../../src/dispatcher/ordering.rs) 判定。后方任意 Blocked 阻止新领取，Recover 先于普通 Ready。运维使用 Agent 内唯一递增的 `Attention.cursor`，独立于目标内 seq。
- 死信通过 `StopReason::Target(TargetLoss)` 确认绑定停用、机器人移除、路由权限撤销或目标消失。其他错误只记录原因。反馈任务与死信一起持久化。`pending_feedback` 只读，`claim_feedback` 按未尝试及到期时间分批预占，并持久化尝试次数及下次可报时间。默认批量 32，退避从核对间隔起倍增至 32 倍，幂等接收并确认后才移除。重启和迟到确认不得重跑任务。
