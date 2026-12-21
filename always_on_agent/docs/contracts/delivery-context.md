# 最小投递字段与可信来源

[返回设计](../api-handler-dispatcher-design.md) · [Timer](timer-integration.md) · [Colink](colink-integration.md)

团队只统一跨模块必须解释的字段及其语义。各适配器可有自己的表示和扩展，不要求共享一个完整的 `DeliveryContext` 类型。需要原样传给下游的扩展单独标明，禁止把任意外部字段作为权限、优先级或路由指令。

## 五个不同的问题

| 问题 | 依据 | 生命周期 |
| --- | --- | --- |
| 发给哪个 Agent | 可信租户和 `agent_id` | 与实例绑定 |
| 恢复哪段执行上下文 | `session_id`，审批另有 `call_id` | 定时每次执行重新分配 |
| 发回哪个 IM 目标 | 渠道绑定、机器人、会话、可选线程 | 注册时保存，执行时重验 |
| 本次记录是否重复 | `event_id`、`message_id` 各自按来源或逻辑输出稳定 | 重试、重放和进程重启时不变 |
| 用户回复了哪条结果 | 已验证的远端消息 ID 或卡片回调 ID | 由发送回执建立精确锚点 |

## 跨模块最小语义

| 字段 | 来源与约束 |
| --- | --- |
| `tenant_id` | 可信租户域，可由已验证的实例上下文提供。样例显式展示 |
| `provider` | 本期 `colink`，未知平台禁止静默改投 |
| `channel_id` | 稳定的渠道配置引用，不能指向另一个租户 |
| `bot_id` | 发送机器人身份。绑定唯一时可从配置解析，但必须能检查是否被更换 |
| `conversation_id` | 原始群聊或私聊，决定目标会话 |
| `thread_id` | 有线程时保留，缺失表示会话本身。不能用执行会话 ID 替代 |
| `sender_id` | 原发起人或本次入站消息的可信发送人。审批操作人需另从当前认证中取得 |
| `source_message_id` | 原 IM 消息 ID，来源提供时保留。用户引用的结果 ID 在 `payload.reply_to_message_id` 中单独表达 |

`agent_id` 由事件或消息外层承载。若内外重复出现必须一致。`sender_id` 仅用于指明原始身份，不授予长期访问权。服务身份到期执行时不得持有用户明文令牌。平台应重新核验机器人、渠道绑定、目标及适用权限。模型只能提供任务、文本和时间规则。禁止让模型或未认证报文改写目的地、选择凭证或指定任意出口地址。

## 同一目标跨越两个执行会话

| 阶段 | 字段位置 | 执行会话 | 目标 |
| --- | --- | --- | --- |
| [收到提醒请求](../examples/reminder-request.json) | `source_metadata` | `session-chat-01` | `chat-8 / thread-3` |
| [注册](../examples/timer-registration.json) | `channel_id` 与 `delivery_metadata` | 不保存为未来执行会话 | 同上 |
| [到期](../examples/followup-fire.json) | `source_metadata` | 顶层无 `session_id` | 同上 |
| [结果](../examples/outbox-reminder.json) | `delivery_metadata` | `session-fire-01` | 同上 |

入口 → Inbox → 可信运行上下文 → Worker / Sender → Outbox 必须能还原同一目标。Timer 分支在注册与触发之间持久保存必要字段。若 Timer 将 `channel_id` 独立存放，到期时将它合回 `source_metadata`。跨服务只转换字段位置，不重新选择目标。

## 保序与回链是不同的索引

保序使用 `(tenant_id, agent_id, provider, channel_id, bot_id, conversation_id, thread_id?)`。线程缺失用明确空值表示。`session_id`、发起人、消息形式和消息 ID 不划分投递队列。普通消息和审批卡如果实际接收目标一致，也要遵守同一调度规则。目的地不同则可并行。

回链键在可信租户、Agent、渠道及机器人范围内区分锚点种类与 ID，按实际唯一域加入会话和线程。消息锚点、卡片锚点及线程索引分开。线程下允许多条历史任务，不用最新值覆盖旧任务。多名用户能看见同一条消息不代表都有权继续任务或审批。
