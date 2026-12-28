# API Handler 与 Dispatcher 本地联调

此模式只处理虚构数据，所有 HTTP 测试仅访问本机。两个进程通过同一个本地目录模拟队列、Agent Bucket 和 Colink 回执。每个进程只绑定一个租户和一个 Agent。本次联调请使用新的空目录，之后的重启和核对继续使用同一目录。目录会保存请求及投递内容，请放在仓库外，勿放入真实账号、业务消息或凭证。

## 快速验证

在 `always_on_agent/` 运行 `cargo test --locked --test flows`。测试自动启动回环 HTTP 服务和两个程序，使用独立的临时目录。单独验证重启可执行以下命令。

```sh
cargo test --locked --test flows processes::
```

用 PowerShell 7 手动运行时，在两个终端中分别进入 `always_on_agent/`。默认端口为 8080。两个终端使用相同的测试目录。换一个新的目录名即可模拟空数据启动。

**终端一**运行 Handler 和模拟 Worker。

```powershell
$env:AOA_MOCK_DIR = Join-Path $env:TEMP 'aoa-demo'
cargo run --locked --bin agent-runtime
```

**终端二**运行 Dispatcher 和模拟 Colink。

```powershell
$env:AOA_MOCK_DIR = Join-Path $env:TEMP 'aoa-demo'
cargo run --locked --bin dispatcher
```

**终端三**在同一工程目录发送文档中的请求。也可以在第二个进程启动前发送，随后观察积压被消费。

```powershell
$base = 'http://127.0.0.1:8080'
Invoke-WebRequest -Uri "$base/ready" | Select-Object StatusCode

function Send-DemoInvocation([string]$Sample, [string]$Caller) {
    $body = Get-Content -LiteralPath "./docs/examples/$Sample.json" -Raw -Encoding utf8
    $headers = @{
        'X-Mock-Time' = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds().ToString()
        'X-Mock-Caller' = $Caller
    }
    if ($Caller -eq 'gateway') {
        $headers['X-Mock-User'] = 'user-9'
        $headers['X-Mock-Session'] = 'session-chat-01'
    }
    Invoke-RestMethod -Method Post -Uri "$base/invocations" -Headers $headers -ContentType 'application/json; charset=utf-8' -Body $body
}

Send-DemoInvocation 'async-mention' 'gateway'
Send-DemoInvocation 'async-mention' 'gateway'
Send-DemoInvocation 'followup-fire' 'timer'
Send-DemoInvocation 'schedule-fire' 'timer'
```

首次向空目录提交，前两次响应的 `event_id` 均为 `im-11`，`duplicate` 依次为 false、true。两次 Timer 触发各产生一条事件，均不携带 `session_id`。共三条逻辑输出。终端二可按 `trace_id` 和 `message_id` 查看投递结果、尝试次数和领取时的排队时间。用 Ctrl+C 停止程序，重新启动后已受理事件仍能去重。

模拟 Worker 仅生成固定文本。输入文本为 `/mock-approval` 时生成一张有效期 30 分钟的测试卡片，授权原发送人。它的回调 ID 随输入事件生成。自动化用例从实际卡片读取 ID，文档中固定的 `card-72` 只适用于配套的卡片样例。一次性和周期触发使用到期报文模拟，示例不会真的等待或注册定时器。

## 配置与隔离

| 环境变量 | 默认值和用途 |
| --- | --- |
| `AOA_MOCK_DIR` | 无默认值。缺失或为空时两个程序均退出。文件以版本号和 JSON 保存，只适合同一台机器上的低负载测试 |
| `AOA_TENANT_ID` / `AOA_AGENT_ID` | `tenant-demo` / `agent-a` |
| `AOA_CHANNEL_ID` / `AOA_BOT_ID` | `binding-2` / `bot-4` |
| `AOA_PORT` | 8080，Handler 固定绑定 127.0.0.1 |
| `AOA_MAX_BYTES` / `AOA_HANDLER_CONCURRENCY` / `AOA_HANDLER_TIMEOUT_MS` | 262144 字节、32 个同时受理的请求、3000 毫秒处理超时 |
| `AOA_UPLOAD_TIMEOUT_MS` | 5000，读取完整请求体的上限，读取期间也占用入口并发名额 |
| `AOA_LEASE_MS` / `AOA_RENEW_MS` | 30000 / 5000，领取租期及 Dispatcher 续租间隔。间隔必须小于租期 |
| `AOA_IO_TIMEOUT_MS` / `AOA_CHANNEL_TIMEOUT_MS` / `AOA_ATTEMPT_TIMEOUT_MS` | 10000 / 10000 / 60000，分别控制存储续租和权限等 I/O、渠道发送与核对、单条处理总时限。总时限须更长 |
| `AOA_RECONCILE_MS` | 30000，待核对记录冷却、后台核对轮询及失效反馈补报间隔 |
| `AOA_DRAIN_MS` | 15000，停止接收和领取后等待在途工作的时间 |
| `AOA_CONCURRENCY` | 4，Dispatcher 并发上限 |
| `AOA_POLL_MIN_MS` / `AOA_POLL_MAX_MS` | 1000 / 5000，空闲时逐步退避并随机错峰，到期即重新查询 |

`GET /health` 表示进程存活。`GET /ready` 每两秒更新一次目录可用性及队列读取结果。请求的模拟认证时间允许与当前时间相差 300 秒，业务体的 `created_at` 不用于验证请求时效。以上数值均为本地默认值。**禁止向公网开放 Mock 入口，禁止在部署环境使用 X-Mock 头作为身份。**

## 运行检查和恢复

`GET /metrics` 返回当前 Handler 进程内的低基数计数，Dispatcher 按核对间隔输出同格式计数快照。包括首次受理、重复、拒绝、慢上传、审批、ACK 耗时总和与超标次数、领取时积压时长、实际渠道请求、预检退避、投递、重试、死信、暂停、查询、回链失败及失效反馈。计数随进程重启清零，业务 ID、消息文本和凭据不作为指标标签。精确百分位使用有界非阻塞耗时采样，详见[验收记录](verification.md)。

进程收到 Ctrl+C 或 Unix SIGTERM 后停止新领取。Handler 先撤销就绪，通知 Mock Worker 完成本次短事务。Dispatcher 等待已领取的投递，超过排空期限后依靠租约、Ledger 和核对恢复。在入口所在的本机环境可执行以下检查。

```powershell
Invoke-RestMethod -Uri "http://127.0.0.1:8080/ready"
Invoke-RestMethod -Uri "http://127.0.0.1:8080/metrics"
cargo run --locked --bin dispatcher -- --attention
cargo run --locked --bin dispatcher -- --reconcile MESSAGE_ID
```

两个命令需要与常驻进程一致的 `AOA_MOCK_DIR`、租户和 Agent。第一条 Dispatcher 命令逐行输出待核对与死信摘要，不含正文。第二条中的 `MESSAGE_ID` 替换为一条待核对记录的 ID，命令只允许渠道查询和必要的本地补写。结果为 Idle 时没有领取到对应记录。没有强制重发命令。

常驻 Dispatcher 定期核对到期记录，等待期间阻塞同一目标，其他目标可继续。失效反馈经 [MockFeedback](../src/mock/queues/recovery.rs) 幂等确认。若渠道和查询均不可用，保留原记录和证据。人工结论必须来自[可信工单适配器](../src/dispatcher/review.rs)，当前仅测试装配。未确认生产保留期前不做自动删除。

本地受控产物仅授权 `report-demo-01` 对应的示例目标，模拟有效期为进程启动后 30 分钟。它仅验证访问控制分支，真实短链、授权及失效由产物服务验证。

## 供各模块接入的边界

| 协作方 | 对接内容 |
| --- | --- |
| Gateway / Timer | [Authenticator](../src/api_handler/http.rs) 绑定原始请求与可信调用方、用户、会话及渠道。真实协议替换 [MockPlatform](../src/mock/peers.rs)。Handler 保留 [事件与响应契约](contracts/event.md) |
| Inbox | [InboxWriter](../src/async_delivery/inbox.rs) 提供 `lookup` 和 `enqueue`。相同来源先查受理记录，新事件再反查和提交。审批同时检查挂起状态、有效期、策略版本和唯一决定 |
| Worker / Sender | [Mock Worker](../src/mock/worker.rs) 通过 `WorkerDependencies` 装配真实接口。`OutboxWriter` 依次写 `WorkerOutput`（先出站，后完成输入），`NotificationWriter` 只接收 `Notification`。共享[业务判重规则](contracts/inbox-outbox.md) |
| Outbox | [OutboxConsumer](../src/async_delivery/outbox/mod.rs) 统一领取、续租、完成、退避、暂停、死信和定向核对。领取时在同一原子操作中执行[目标顺序规则](../src/dispatcher/ordering.rs)并分配递增代次 |
| Agent Bucket / LakeBase | [Bucket](../src/bucket.rs) 需要按键读取、原子首次创建和版本条件写。[Bindings](../src/correlation/store.rs) 保存精确锚点及线程候选，[LedgerStore](../src/dispatcher/ledger.rs) 实现统一的 `Ledger` 接口。存储按代次、租约和版本校验每次更新 |
| 渠道与权限 | [RouteCheck 和 Channel](../src/dispatcher/service.rs) 分别负责发送前权限检查和渠道投递、核对。二进制默认使用 MockColink。[HTTP 连接器](../src/dispatcher/colink.rs) 在本地测试服务上验证，路径 `POST /messages`、`POST /cards` 和 `GET /deliveries` 暂定。鉴权由出口负责，受控产物引用由可信服务解析 |

普通消息仅映射文本和引用 ID。来源字段按 [Route](../src/delivery.rs) 显式映射。需要新增扩展时请同步更新适配器、语义指纹和样例。定时回调内容仍由 Timer 按契约提供。审批回调按已认证操作人及已确认的卡片反查，提前到达且有登记凭据时短暂返回 `503 anchor_pending`。当前预留窗口最多两分钟，并受审批截止时间限制。新决定须在 Inbox 原子写入时校验有效期。通过 `Queues::revise_approval` 模拟撤销或策略更新。首次决定与锚点一起记录在事务库，已决定的调用不再开放。

投递前记录发送意图。已有回执时仅补回链及完成状态。未知结果先查渠道，无法确认时暂停同目标并记录告警，其他目标继续。查询能力恢复后，内部任务可调用 `Dispatcher::reconcile_held(message_id)` 重新核对。尚无成功证据时，只有权威查询明确确认未投递才恢复普通退避。已有成功证据时只能补回链和队列状态。当前未启用任何基于平台幂等窗口的重发，也未暴露人工操作 HTTP 接口。

## 验证范围

这些用例验证模块行为，编号对应[完整验收计划](acceptance-tests.md)中的相关子场景。

| 文件 | 主要覆盖 |
| --- | --- |
| [admission.rs](../tests/flows/admission.rs) | T02～T06、T10～T11、T21、T26～T29 的并发去重、权限、提交结果未知、唤醒失败、事件时间和审批冲突 |
| [contracts.rs](../tests/flows/contracts.rs) | 受理记录、回调 ID 占用、授权变更、事务回滚、失租、静默结算和 UTC 指纹 |
| [leases.rs](../tests/flows/leases.rs) | 依赖缺失、租约交接、旧令牌、发送前复核、权限预检独立退避 |
| [recovery.rs](../tests/flows/recovery.rs) | T12、T14～T17、T23～T24 的目标互斥、紧急例外、旧租约、待核对领取、回执恢复与独立通知 |
| [colink.rs](../tests/flows/colink.rs) | T14、T16、T20、T25～T26 的模拟 HTTP、限流、回执冲突、补回链且不重发、原线程回复和卡片字段 |
| [ingress.rs](../tests/flows/ingress.rs) | 请求大小、慢上传、重复字段、提交超时、就绪与停机 |
| [operations.rs](../tests/flows/operations.rs) | 故障注入、回执暂存、补查与人工审计、双目标并发、真实退避、注册样例重放、补报及排空 |
| [profile.rs](../tests/flows/profile.rs) | 首次受理、重复与回复三条路径的延迟样本 |
| [processes.rs](../tests/flows/processes.rs) | T01、T06、T09、T11、T26 的两个独立进程、离线积压、重启去重和跨进程回链 |

仍需独立验证真实 Gateway 和 Timer 身份、任务授权撤销、Worker 和 DSH 执行、注册和补投、LakeBase 事务、Bucket 的跨沙箱条件写、Colink 实际投递与凭证注入。退避预算已用真实时钟及本地替身验证。真实故障演练、告警平台接入、归档策略及正常负载 ACK P95 尚未验收。

## 真实依赖的开关与复验

`AOA_BACKEND` 默认 `mock`，需要 `AOA_MOCK_DIR`。真实接入未通过前 `lakebase` 及未知值均在启动时拒绝，详见[团队交接清单](team-integration.md)。单机文件仅用作测试数据。新测试建议使用空的独立目录，保留原目录用于取证。

[联合回归](../tests/flows/regressions.rs)覆盖普通线程登记、回执备份与人工核对、排空中断、撤销、实例及原目标校验、定时反馈与失败重领。[适配测试](../src/async_delivery/team.rs)使用团队的 PgInbox、PgOutbox 与 FakeDb。ACK 时延分布按固定事件类型输出累计微秒桶，人工核对结果使用独立计数器。
