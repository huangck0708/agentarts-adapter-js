# 常驻智能体本地验证记录

[设计与接口](api-handler-dispatcher-design.md#公共接口定版) · [本地操作](local-mock.md) · [完整验收计划](acceptance-tests.md) · [外部依赖](decisions/external-dependencies.md) · [团队实现与 PR 复验](team-integration.md)

## 本次范围

在 Windows 本机验证 Rust 的 Handler、Dispatcher、Correlation 和 Ledger。主链路中 Gateway、Timer、[Worker](../src/mock/worker.rs)、队列、LakeBase、Agent Bucket、工单和产物授权使用替身。渠道测试使用 MockColink 或本机回环 HTTP 服务。无真实外发或云上凭证。

| 关注点 | 验证证据 | 通过条件 |
| --- | --- | --- |
| 入站与审批 | [受理](../tests/flows/admission.rs)、[事务](../tests/flows/contracts.rs)、[HTTP 边界](../tests/flows/ingress.rs) | 重投、改投、审批策略变化、事务回滚、超时重投、慢上传和停止受理符合契约 |
| 投递可靠性 | [发送资格](../tests/flows/leases.rs)、[故障恢复](../tests/flows/recovery.rs) | 目标内互斥，失租的原持有者不再发起请求，预检退避保留发送预算 |
| 渠道边界 | [连接器](../tests/flows/colink.rs) | 未授权目标或失效产物不发出。相互矛盾的回执不登记。只有可信终态未送达才能重试 |
| 恢复与工单 | [故障注入](../tests/flows/operations.rs) | 已成功但 Ledger 写失败时按有效租约暂存。待核对只查证，补证后不再次外发。人工证据须匹配当前消息、尝试和目标 |
| 定时与进程 | [注册样例重放和反馈](../tests/flows/operations.rs)、[双进程](../tests/flows/processes.rs) | 两类定时样例重新加载后回原目标，丢 ACK 不重复执行。目标失效补报可跨重启。双程序能消费积压、共享审批锚点 |
| 三阶段回归 | [组合回归用例](../tests/flows/regressions.rs) | 外发前撤销、超时与停机保留回执、回复锚点隔离、租户和来源隔离、错误目标回滚、审批续办保留定时来源、失败反馈不阻塞后续任务 |
| 团队实现对接 | [字段转换](../src/async_delivery/team.rs)、[启动检查](../tests/flows/processes.rs) | 使用合入 #61 后的 PgInbox、PgOutbox 和 FakeDb 检查映射。两个进程都拒绝未验证的真实后端。未用真实数据库或团队 Worker 的执行循环跑端到端 |

同步 #61 后，常规检查包含 159 个单元测试、81 个集成测试和 1 个编译期反例，合计 241 项。默认特性的 Debug、全特性的 Debug 和 Release 均通过。格式和全目标、全特性严格 Clippy 检查通过。另以 Release 单独执行真实时钟退避和 ACK 采样，两项均通过，去重后共 243 项。

上轮在 `08f2387` 上复现回链预留慢写和慢读导致的不可重试 409。修复后，七项回链和租约测试连续三次通过。首次全特性 Debug 测试与 Release 编译并行时，慢渠道和延迟回执两项测试曾报 `Queue`。首次默认特性测试中，慢读用例在回执收尾时曾报 `Correlation(Conflict)`。保持租约、延迟与断言不变，分开执行后，默认特性全套及全特性 Debug、Release 集成测试各连续三次通过。偶发错误的原因尚未确认，建议在目标环境的高负载场景复验短租约续期和回执收尾。

## PR #62 检视回归

| 原意见 | 测试与预期 |
| --- | --- |
| [合入 #61 后定时事件断言编译失败](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5043580681) | [Handler 到 PgInbox](../src/async_delivery/team.rs)。将 `4cd0915` 同步到 `bd0ee7e` 后，`cargo test --lib --no-run` 复现两处 E0609。改从 `ClaimedEvent.event` 读取字段后编译通过。两类定时样例均保留来源事件 ID、类型和正文，入队时无执行会话 |
| [首次写入跨过租约期限](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5043293276) | [首次写入延迟与预留丢失](../tests/flows/regressions.rs)。租约 1200 毫秒，每 350 毫秒续租。首次写入至少等待 1450 毫秒且让前四次心跳读到空槽。渠道接收后立即引用，登记前返回可重试的 503，登记后原样重投返回 202。单独模拟预留丢失，确认未外发且账本发送次数为零 |
| [查询期间预留续期](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5043293282) | [线程摘要慢读](../tests/flows/regressions.rs)。租约 600 毫秒，每 100 毫秒续租。读取旧会话的线程摘要延迟 700 毫秒，引用新消息返回可重试的 503，未错误入队。补链后重投返回 202 |
| [续租期间回链预留提前失效](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5043104351) | [延迟回执与过期心跳](../tests/flows/regressions.rs)。租约 600 毫秒，每 100 毫秒续租，渠道接收 1050 毫秒后仍暂扣回执。有线程和无线程的合法引用均返回可重试的 503，完成登记后原样重投返回 202。旧代次、其他会话和待核对领取不能延长期限，迟到心跳不能重建预留 |
| [待核对时线程回退](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042835789) | [重新加载后复验](../tests/flows/regressions.rs)。精确命中有效，待登记过期后同会话可回退，跨会话拒绝，重复核对不重置等待时间 |
| [心跳续租](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042835984) | [慢渠道](../tests/flows/leases.rs)。一次调用持续 1.4 秒，超过首个 1 秒租约，成功、重试和死信三条路径均核对 Outbox 与 Ledger |
| [结算失败](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042836169) | [故障注入](../src/mock/worker.rs)。覆盖开始事务、写入输出、完成输入、提交、回滚、未知结果及失租。确定失败后可领取其他事件 |
| [限流等待上限](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042836330) | [回环 HTTP](../tests/flows/colink.rs)。正常 120 秒退避不缩短，超长等待、整数溢出及远期日期进入可见死信 |
| [重领后迟到的通知](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042889565) | [通知回放](../tests/flows/regressions.rs)。旧租约无法提交新消息，原样回放幂等，改动内容冲突，新租约可继续写入 |
| [并发登记精确回链](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042889573) | [读取间隙故障注入](../tests/flows/regressions.rs)。首次精确读取后完成新会话的绑定并清除预留，优先命中新会话 |
| [定时通知与结果会话](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042889580) | [两类定时触发](../tests/flows/regressions.rs)。拒绝首次通知自报的会话和错误的最终会话，重启重领沿用同一执行会话 |
| [无线程引用](https://github.com/huaweicloud/agentarts-adapter-js/pull/62#discussion_r5042889585) | [HTTP 回复重投](../tests/flows/regressions.rs)。预留期返回可重试 503，补链后相同事件返回 202，未关联的消息仍返回 409 |

## 四轮复审问题与本次修复

| 编号 | 本地实现与复验位置 | 真实接入仍需确认 |
| --- | --- | --- |
| R01 至 R04 | [回链预留](../src/correlation/store.rs)、[最终授权与回执备份](../src/dispatcher/service.rs)、[人工补证](../src/dispatcher/review.rs)、[排空](../src/dispatcher/runtime.rs)。组合故障见[回归用例](../tests/flows/regressions.rs) | 跨沙箱可见性、强杀与失租后的渠道核对。最终授权完成后发生的撤销仍须在审批答复提交时拦截 |
| R05、R06 | [队列替身与原目标复核](../src/mock/queues/transaction.rs)、[结算接口](../src/async_delivery/worker/mod.rs)。验证实例错配拒绝、输出换目标拒绝、Sender 和审批续办的定时来源 | 同一存储通道上的顺序写入，写入失败与响应未知时的恢复 |
| R07 至 R09 | [反馈领取](../src/mock/queues/recovery.rs)、[目标保序](../src/dispatcher/ordering.rs)、[执行替身](../src/mock/worker.rs)。验证机器人移除、跨页补报、后序在途消息和终止失败释放执行位 | 管理方幂等收取、真实租约接管、目标内保序和跨目标并发 |
| R10 至 R12 | [入站校验和审计](../src/api_handler/ingest.rs)、[分事件指标](../src/metrics.rs)、[接口适配](../src/async_delivery/team.rs)。验证保留字段、可信来源域与启动限制 | Gateway、Timer 的 ID 唯一域，日志与指标平台接入，团队实现与可靠链路的完整装配 |

## ACK 延迟

使用 [profile.rs](../tests/flows/profile.rs) 在 Release 下采样。每种路径单独创建本地队列，预热 5 次，随后每批 4 个并发请求，共 25 批。首次入队和引用回复每次使用新事件 ID，重复路径重投同一已受理事件。三组共 300 个计入统计的请求，不包含预热。测试进程使用同一台机器的 HTTP 客户端和文件存储，未启动实际 DSH 执行。

Handler 从完整请求体读完开始计时，包含认证、反查、提交和 ACK 响应构造。回环计时包括本机客户端发送至收到并解析响应。单位均为毫秒，百分位取排序后第 ⌈样本数 × 分位数⌉ 个样本。

| 路径 | 计时范围 | 样本数 | 失败数 | P50 | P95 | P99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 首次入队 | Handler | 100 | 0 | 33.64 | 58.85 | 62.14 |
| 首次入队 | 回环 HTTP | 100 | 0 | 34.09 | 59.32 | 62.66 |
| 已受理重投 | Handler | 100 | 0 | 0.84 | 2.43 | 8.11 |
| 已受理重投 | 回环 HTTP | 100 | 0 | 1.06 | 2.79 | 9.05 |
| 引用回复反查 | Handler | 100 | 0 | 38.12 | 63.49 | 65.76 |
| 引用回复反查 | 回环 HTTP | 100 | 0 | 38.53 | 63.91 | 66.17 |

本次样本用于本机回归。三条路径的 Handler P95 均低于 200 毫秒。首次入队和引用回复反查的 P99 分别为 62.14 和 65.76 毫秒。每组只有 100 次样本，仍需在目标环境复验尾部延迟。生产验收还需明确正常负载、冷启动与网络开销，在目标环境验证 Gateway、真实数据库、Bucket、Worker 和渠道依赖接入后的 P95、P99 与失败率。

## 故障演练

使用真实时钟运行明确未送达的重试路径。每次重新构造 Dispatcher 并从共享目录恢复，检查退避期内无法提前领取。最终 Release 复验中，四次尝试在累计约 0.06、10.12、40.16 和 100.22 秒完成。第四次失败进入死信，后续轮询不再发送。

回链测试在精确记录和线程摘要的不同写入阶段注入故障。并发读写、恢复重放、摘要未完成与多候选场景分别验证。单机文件条件写只能验证替身行为。跨沙箱一致性、真实进程在各个外发窗口被终止、平台查询的终态保证、工单鉴权、归档和指标接入仍需联调。Unix SIGTERM 分支需要在 Linux 运行时验证。

## 复现

在 `always_on_agent/` 下执行。即使设置了外部 `CARGO_TARGET_DIR`，LakeBase 凭据测试也会在本目录的 `target/` 下创建测试文件。最后两项独立运行，避免常规 CI 等待百秒级真实退避或把其他测试的负载混入延迟采样。

```powershell
New-Item -ItemType Directory -Force -Path ./target | Out-Null
cargo fmt --all -- --check
cargo check --locked --all-targets --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo build --release --locked --all-features --bins
cargo test --locked
cargo test --locked --all-features
cargo test --release --locked --all-features
cargo test --release --locked --all-features --test flows real_backoff_after_restart -- --ignored --nocapture
cargo test --release --locked --all-features --test flows ack_profile -- --ignored --nocapture
```
