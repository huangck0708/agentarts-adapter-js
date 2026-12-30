# 与已合入队列、LakeBase、Worker 的交接及复验

[设计](api-handler-dispatcher-design.md) · [J 组决策](decisions/decision-records.md) · [真实依赖](decisions/external-dependencies.md) · [适配代码和测试](../src/async_delivery/team.rs)

## 接入范围

本次基线为 [#59](https://github.com/huaweicloud/agentarts-adapter-js/pull/59) 的 `88f8751`、[#60](https://github.com/huaweicloud/agentarts-adapter-js/pull/60) 的 `8d2b086` 和 [#61](https://github.com/huaweicloud/agentarts-adapter-js/pull/61) 的 `4cd0915`。沿用目标分支的公开接口与测试。后续修复由对应模块维护者提交。本页跟踪在 Handler 和 Dispatcher 启用真实依赖前所需的证据。

- 两个二进制入口缺省只接受本地模式并要求显式设置 `AOA_MOCK_DIR`。设置 `AOA_BACKEND=lakebase` 时在绑定网络端口、打开 Mock 目录或访问远程服务之前退出，报告缺少的能力。未知模式也会退出。禁止只改名称或通过环境声明绕过检查。
- [可靠链路接口](../src/async_delivery/mod.rs) 描述 Handler、Dispatcher 需要的行为。[团队队列](../src/inbox/mod.rs)、[出站存储](../src/outbox/mod.rs) 和 [Worker](../src/worker/mod.rs) 是独立的已合入实现。现有可执行程序运行 [Mock Worker](../src/mock/worker.rs)，没有调用 #61 更新后的消费循环。
- `inbox_projection` 在绑定范围内把可信的审批主体映射为 #59 的 `operator_id`，保留 `actor_id`，核对调用、决定及回调 ID。定时事件投影不填执行会话。#61 将领取结果封装为 `ClaimedEvent`，外层 `event_id` 是平台事件实例 ID，内层 `event.event_id` 是来源事件 ID。事件类型和正文从内层 `event` 读取。`outbox_projection` 独立传递目标。两者只验证数据转换，不替代受理记录、策略原子写、恢复证据或调度语义。
- [Data API](../src/lakebase/data_api.rs) 每条语句自动提交，commit 和 rollback 无法提供多语句原子性。结算通道由 [SettlementWrites](../src/async_delivery/worker/mod.rs) 提供，同一存储通道类型不等于持久化事务。结算顺序为「先入队输出，再完成输入」，靠幂等入队、租约围栏与 settlement 核对收敛；中途失败、响应未知和恢复仍需真实库验证。

## 已有检视意见如何复验

原 #59 和 #60 下共 14 条行内意见，均有后续 PR 修复的回复。下表按合入代码重新核对。旧代码路径发生变化时，以同一业务结果复验。不能仅凭线程回复或迁移文件存在即开放真实接入。

| 原意见 | 当前处理及负责方 | 后续 PR 必测 |
| --- | --- | --- |
| [59 · JSON 开销](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030524535) | Handler 有请求体上限。Inbox 自身解析仍重复检查字符串尾部 | 按大小倍增多字节文本，验证耗时增长及解析前限长 |
| [59 · 并发审批](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030524871) | Inbox 仍先读再写。可靠替身在一次条件写中提交 | 并发 allow 与 deny 只落一个决定和一个事件 |
| [59 · 领取时间](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030525254) | 存储仍把来源 created_at 同时用于可领取时间 | 未来时间戳不得导致已 ACK 的事件无限等待 |
| [59 · 审批过期](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030525655) | 已解析期限，仍需在提交点核实可信挂起状态 | 过期、撤销、版本变更时首次答复均拒绝，原已受理回放保持幂等 |
| [59 · 迁移脚本](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030525980) | [三份 SQL 已存在](../src/lakebase/migrations/README.md)，原缺文件问题已有变化 | 在空库迁移并复核唯一约束、索引和并发行为 |
| [59 · Worker 单活](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569517) | 按已选事件进行条件更新还需证明 Agent 范围互斥 | 两个连接交错领取不同批次，单 Agent 只能有一个执行者 |
| [59 · 过期 Worker](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569527) | 当前版本没有自动租约到期与回收 | 超期未回收时旧句柄 complete 和 fail 均失效，重启可接管 |
| [59 · 审批字段](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569540) | 已在本分支通过可信字段投影及 PgInbox + FakeDb 验证，未走另一 HTTP 入队入口 | 复用标准审批样例，验证版本、有效期、操作人及调用在存储端一致 |
| [59 · 再次超时](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569546) | 原回收路径已变化，当前自动回收能力缺失 | 连续两次超期均能核对，只处理当前代次，成功证据不可降级 |
| [59 · 未知结果旧租约](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569555) | 当前 mark_unknown 仍保留 dispatching 令牌 | 转核对时旧句柄立即失效，普通 retry、renew、完成都应被拒 |
| [59 · 旧句柄死信](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569563) | 当前 MARK_DEAD 仍允许 pending | 重试后旧句柄不能标死信，超期拒绝，预算清扫独立执行 |
| [59 · 稳定消息键](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569573) | 合入版改成每次插入新记录，原来静默跳过的行为已变化，仍缺业务唯一性 | Worker 和 Sender 同 ID 同内容只一条，改正文、目标或会话必须报冲突 |
| [59 · 地址回读](https://github.com/huaweicloud/agentarts-adapter-js/pull/59#discussion_r5030569587) | 适配用例验证独立元数据写入和消息 ID 回读，现有 Delivery 不能独立提供完整投递信息 | 无线程、不同会话同名线程、审批卡都要回读完整 Route，禁用正文猜地址 |
| [60 · 定时新会话](https://github.com/huaweicloud/agentarts-adapter-js/pull/60#discussion_r5040762105) | #61 的 [Worker](../src/worker/mod.rs) 按平台事件实例 ID 派生 `task-{id}` 会话，读取 `callback_event.text`。[单测](../src/worker/tests.rs) 已覆盖两类到期事件 | 联调验证同一实例重放复用会话、不同实例独立、普通消息不占用保留前缀，结果仍回原目标 |

## 检视意见之外仍需验证的接口要求

| 能力 | 维护方及解除条件 |
| --- | --- |
| 受理与去重 | Handler 侧复验来源作用域、已提交指纹快查、审批唯一决定（消费方校验）、同决定不同回调 ID、错误分型及 T02、T03、T05、T27 至 T29 |
| 结算顺序与幂等 | Worker 与存储层共用通道。按可信 Claim 核对目标，先入队输出再完成输入，响应未知先查持久化状态。覆盖 T08 和失败后重领 |
| 执行与续办 | Worker 验证不同定时来源的新会话、调用独立恢复、挂起策略、Final、Question 与 Silent 结算。审批后仍能追溯原始定时任务。覆盖 T09、T21、T26、T30 |
| 队列领取与恢复 | Dispatcher 侧复验 E02、E03、代次续租、最终授权、Held 备份、重启及反馈。#59 当前 Agent 串行模型尚不能满足不同目标并发。覆盖 T12 至 T19、T24 |
| 通知 | 通知侧验证服务端从运行上下文取得稳定来源键、当前租约、已分配的执行会话及原目标，旧租约不能新增通知，Sender 只能提交普通通知，复验 T23、T30 |
| 存储和渠道 | 渠道侧验证跨沙箱条件写、真实身份及渠道查询、待登记回复和工单权限。统一外发证据权威来源，禁止两个独立对账任务同时恢复同一条消息 |

后续 PR 合入后先跑现有契约测试，再用真实库和独立进程重复上表场景。记录提交、运行环境、失败注入位置、队列与 Ledger 最终状态及渠道实际调用数。只有完成可靠接口装配、全部能力复验和外部联调，才允许修改启动检查。不要把删除待办字符串当成接入完成。
