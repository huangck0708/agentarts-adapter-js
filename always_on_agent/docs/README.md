# 常驻智能体的异步消息与定时投递

这组文档约定每个 Agent 的两个常驻进程如何接收事件、驱动执行、投递到 Colink，以及如何把用户答复接回原任务。Handler、Dispatcher、回链与投递记录已接入[本地双进程模拟](local-mock.md)。[本地验证记录](verification.md)列出故障复现、耗时与测试边界。真实服务接入和业务验收状态见[联调清单](decisions/external-dependencies.md)与[验收计划](acceptance-tests.md)。

[团队实现对接与 PR 检视意见复验](team-integration.md)列出当前已验证的接口和真实启用条件。

**先读 [API Handler 与 Dispatcher 详细设计](api-handler-dispatcher-design.md)**。团队接入从[公共接口定版](api-handler-dispatcher-design.md#公共接口定版)开始。联调时沿两条路径选取相同的示例 ID，便于各模块分别实现。

| 场景 | 输入 | 核对结果 |
| --- | --- | --- |
| 异步长任务 | [用户 @](examples/async-mention.json) → [首次受理](examples/ack-accepted.json) 或 [重复受理](examples/ack-duplicate.json) | [结果入队](examples/outbox-message.json) → [投递回执](examples/receipt.json) → [引用回复](examples/thread-reply.json) |
| 一次性提醒 | [注册请求对应的 IM 消息](examples/reminder-request.json) → [注册示例](examples/timer-registration.json) | [到期事件](examples/followup-fire.json) → [新执行会话回原 IM 目标](examples/outbox-reminder.json) |
| 周期任务 | [周期间隔配置](examples/schedule-registration.json) → [本次到期](examples/schedule-fire.json) | 同一计划时刻重投只入队一次，下一次计划时刻获得新的事件 ID |
| 审批 | [审批卡入队](examples/outbox-card.json) → [卡片回执](examples/card-receipt.json) | [审批回调](examples/approval-reply.json) → [反查后的入队事件](examples/approval-event.json) |
| 冲突 | [回链与网关会话冲突](examples/conflict.json) | HTTP 409，禁止跨会话续跑 |

## 按模块查阅

| 负责模块 | 实施依据 | 交付给其他模块的结果 |
| --- | --- | --- |
| API Handler / Agent Gateway | [事件与 HTTP](contracts/event.md)、[投递信息](contracts/delivery-context.md) | 可信身份、标准事件、幂等受理回执 |
| Inbox / Outbox / LakeBase | [队列与事务](contracts/inbox-outbox.md) | 来源幂等去重、消费方审批唯一、分目标领取、可恢复租约 |
| Worker / Adapter / Sender | [执行与写入](contracts/worker-integration.md) | 会话选择、结算、主动通知和审批上下文 |
| Timer / 定时插件 | [注册与触发](contracts/timer-integration.md) | 原始目标、稳定触发 ID、重投与推进规则 |
| Dispatcher / Correlation / Ledger | [Colink 与恢复](contracts/colink-integration.md) | 平台回执、回复锚点、投递记录和故障处置 |
| 联调和验收 | [验收用例](acceptance-tests.md)、[外部依赖清单](decisions/external-dependencies.md) | 按批次区分模拟、真实环境、性能及故障恢复证据 |

[58 项决策记录](decisions/decision-records.md) 区分团队约定、交付流程和外部假设。所有 JSON 都是虚构的逻辑样例，省略真实认证头。外部服务的线上 API 以双方联调确认为准。
