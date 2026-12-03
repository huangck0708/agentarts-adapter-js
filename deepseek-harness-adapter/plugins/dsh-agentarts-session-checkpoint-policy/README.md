# AgentArts 会话检查点策略

包名 `@agentarts/dsh-agentarts-session-checkpoint-policy`，适用于 DSH `0.2.2-rc.3`。

bundle 替换 DSH 的默认 `session-checkpoint-policy`。它按会话事件序号跳过冗余 `flush`，并将白名单内纯只读工具的检查点集中到下一步、模型请求或有副作用的顶层工具之前。有待持久化事件时，检查点失败会阻止相关模型请求或工具调用。这个保证覆盖调用前的会话记录。

## 启用

设置 `DSH_CLOUD_PERF=checkpoint`，重新执行 `agentarts-adapter prepare-profile` 后启动。该策略可搭配 DSH 原生 JSONL 后端使用。

## 配置

配置行 ID 为 `dsh-agentarts-session-checkpoint-policy`。

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `skipCleanFlush` | `true` | 上次成功刷盘后没有新事件时跳过刷盘 |
| `readOnlyToolCheckpoint` | `step-boundary` | 合并只读工具的检查点，设为 `every-call` 可恢复逐调用检查点 |
| `readOnlyTools` | `[read, glob, grep, read_image]` | 可延后检查点的纯只读工具名单 |

从 `DSH_CLOUD_PERF` 移除 `checkpoint` 并重新准备 profile，即可切回默认策略。
