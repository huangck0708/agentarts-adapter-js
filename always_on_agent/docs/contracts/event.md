# 入站事件与 HTTP 契约

[返回设计](../api-handler-dispatcher-design.md) · [队列约束](inbox-outbox.md) · [JSON 样例索引](../README.md)

## 调用方向与信任边界

本期暂定 `POST /invocations`，`Content-Type: application/json`。调用目标是沙箱 1 的 API Handler。Worker 调用 Managed Agent 的同名执行接口属于另一个服务，使用独立的地址、身份和请求类型。部署时必须显式配置这两个目标。

Gateway 转发已解包的用户事件，Timer 以平台服务身份提交到期事件。Handler 按实际接入协议验证调用方凭据、请求完整性、时效和事件权限，并对照实例绑定校验租户及 Agent。身份和授权以认证结果为准。客户端自行提供的同名字段不能提升权限。真实签名字段、可接受时差、重放窗口和受信转发方式待双方确认，不能把未验证的请求头当作身份。样例只描述业务体。

| 调用方 | event_type | 执行会话要求 | 归一化结果 |
| --- | --- | --- | --- |
| Gateway | `user_message` | 必须有网关签发的可信 ID。显式回复还需校验锚点 | `UserMessage { session_id }` |
| Gateway | `mention` | 必须有可信 ID，@ 的目标与实例一致 | `Mention { session_id }` |
| Gateway | `approval_reply` | Handler 由卡片反查 session 与 call，若同时有网关会话则须一致或有明确跨会话授权 | `ApprovalReply { session_id, call_id }` |
| Timer | `followup_fire` | 顶层禁止 `session_id`，一次性注册 ID 稳定 | `FollowUpFire` |
| Timer | `schedule_fire` | 顶层禁止 `session_id`，计划时刻固定 | `ScheduleFire` |

所有进入 Inbox 的事件都经 Handler。其他类型在当前路由上拒绝。执行会话标识与 `source_metadata.conversation_id` 互相独立。

## 最小事件信封

| 字段 | 类型与约束 | 谁提供 |
| --- | --- | --- |
| `event_id` | 非空字符串，源内稳定。重试沿用 | Gateway 或 Timer，Handler 验证 |
| `agent_id` | 非空字符串，等于沙箱绑定值 | 可信路由或订阅绑定 |
| `event_type` | 上表枚举 | 来源适配器 |
| `session_id` | 条件必填，定时事件连空值也不传 | 网关或审批回链 |
| `source_type` | 普通消息和 @ 为 `im`，审批为 `callback`，一次性为 `followup`，周期为 `timer` | Handler 按调用方和事件类型核验 |
| `source_metadata` | JSON 对象，见 [原目标字段](delivery-context.md) | 可信入站或注册时保存的目标 |
| `created_at` | 带时区的事件产生时间，重投保留。不能替代本次请求认证时间 | 事件产生方 |
| `payload` | JSON 对象。消息含文本，回复含被引用 ID，审批含回调关联和选择，定时含任务及回调内容 | 来源适配器 |
| `trace_id` | 排障标识，可由入口补齐。重新发起请求时可变化 | 链路追踪上下文 |

样例采用 snake_case。Rust 现有 `Event.kind` 表达 `event_type` 及类型相关 ID，`source_metadata` 与 `payload` 对应 UTF-8 JSON 字节，`created_at` 转为绝对时间。审计和 trace 可以由伴随上下文承载。各来源保留自己的扩展字段，不强制建立完整统一的 Rust 投递类型。

## 来源去重与内容冲突

去重键是结构化元组 `(tenant, agent, trusted_source, id_scope, event_id)`。字段分别编码，避免直接拼接任意字符串。IM 范围由渠道绑定、机器人及来源 ID 的实际唯一域确定。若来源只保证会话内唯一，则加入会话标识。Timer 范围包含服务注册域及触发类型。幂等范围必须取自可信绑定，不能用可变的正文或任意目标绕过去重。

同一键对比已归一化的业务内容、操作人、目的地、执行会话、引用及定时任务语义。排除 trace、重试序号、传输签名与本次到达时间。字段顺序变化不产生新事件。相同内容只受理一次，不同内容或目标返回 409。审批的调用级唯一性由消费方在挂起状态上校验，Inbox 只按来源键去重。每次重新鉴权后先按 `SourceRecord` 查受理记录，匹配则直接返回重复 202。新事件再执行回复反查，最终唯一性由 [Inbox 原子操作](inbox-outbox.md) 保证。

## HTTP 结果

| HTTP | 建议结果或错误码 | 处置 |
| --- | --- | --- |
| 202 | `accepted`，返回 `event_id` 与布尔 `duplicate` | [首次](../examples/ack-accepted.json) 为 false，[重复](../examples/ack-duplicate.json) 为 true。两者都终止本次投递重试 |
| 400 | `invalid_event` / `unexpected_session` | 缺少必需字段、枚举或格式错误、到期事件含执行会话。修正报文后再提交 |
| 401 | `unauthenticated` | 认证失败或请求过期，先恢复有效身份 |
| 403 | `forbidden` / `approval_expired` | 租户、Agent、事件权限或审批人无权，或挂起调用已撤销、过期或策略版本不符。禁止透出其他租户的信息 |
| 409 | `session_conflict` / `idempotency_conflict` / `decision_conflict` / `anchor_conflict` | [冲突示例](../examples/conflict.json)。不得无条件重试或降级为普通聊天 |
| 413 | `payload_too_large` | 超过请求体限制，不进入业务处理 |
| 429 | `overloaded` | 入库前限流，按退避提示携带原 ID 重试 |
| 503 | `storage_unavailable` / `commit_unknown` / `upload_timeout` / `anchor_pending` | 临时不可用、提交结果未知或刚发送尚未完成锚点登记。保留原业务内容及 ID 退避重投 |

错误码名称与短暂回链登记窗口属于联调建议。明确过期、歧义或不可恢复的回链不自动重试。仅在可信证据表明登记仍进行时使用 `anchor_pending`。缺少审批授权资料时禁止放行。重投重新验证请求时效，不能复用过期认证材料。授权通过后，已持久化的完全相同请求即使原任务已完成也返回重复回执。

## 延迟与故障边界

入站先检查就绪状态、取得并发许可，再按大小限制和独立超时读取请求体。超过容量立即返回 429，慢上传超时返回可重试 503。JSON 各层重复键、在回调中夹带执行会话或审批控制字段一律拒绝。进入业务处理后超时按提交结果不明返回 503。所有重试必须保留原业务 ID。

正常负载、实例已就绪时，从完整请求到达 Handler 到返回 ACK 的 P95 ≤ 200 ms，包括认证、必要反查和持久化。并列报告 P99、失败率、网关耗时和冷启动耗时。200 ms 是性能目标，不能用提前 202 或丢弃慢请求达标。已入库后，唤醒通道满、断开或 HTTP 响应丢失都不删除事件。记录通知失败，Worker 补拉或上游按原 ID 重投。

## 认证声明和保留字段

Gateway 的 `id_domain` 与 Timer 的 `registration_domain` 由认证适配器从可信来源配置确定。重投保持一致。测试专用的 `x-mock-domain` 只用于本机区分不同来源 ID 空间。真实网关不得采信未经验证的请求头或根据正文重新划分范围。

定时与审批答复在归一化之前检查 `source_metadata`、`payload` 和 `payload.callback_event`。其中执行会话、调用 ID、审批身份、授权名单、策略版本、截止时间和目标覆盖字段一律拒绝。审批回链成功后才由 Handler 生成对应可信字段。拒绝、重复和提交结果分别记录脱敏主体及可取得的锚点或调用摘要。
