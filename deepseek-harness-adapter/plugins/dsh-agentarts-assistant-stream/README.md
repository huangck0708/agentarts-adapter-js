# AgentArts 助手流式输出

包名 `@agentarts/dsh-agentarts-assistant-stream`，适用于 DSH `0.2.2-rc.3`。

插件监听 `agent/assistant-stream`。它立即转发首段可见正文，合并后续分片，并在已发出预览的尝试失败或放弃时通知接收端撤回。

## 启用

在 Adapter 中设置 `DSH_CLOUD_PERF=stream`，重新执行 `agentarts-adapter prepare-profile` 后启动。ACP profile 使用 `session/update` JSON-RPC 通知。设置 `AGENT_RUNTIME_TYPE=DSH_HEADLESS` 时，Headless profile 使用 NDJSON 的 `text_delta` 和 `attempt_reset`。ACP 下可用 `DSH_ACP_TOKEN_STREAM=0` 关闭预览。

在独立 DSH profile 中添加本 bundle 后，用 profile patch 显式启用对应传输格式。例如 Headless `--json` 使用以下配置：

```yaml
- id: dsh-agentarts-assistant-stream
  disabled: false
  config:
    transport: headless
```

## 配置

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `transport` | 启用时必填 | `acp` 或 `headless` |
| `enabled` | `true` | 控制已挂载插件是否输出预览 |
| `sink` | `stdout` | 输出到 `stdout`、`stderr` 或 `file` |
| `filePath` | 无 | 当 `sink: file` 时指定追加写入的路径 |
| `emitReasoning` | `false` | 随正文输出推理分片，Adapter 的 ACP profile 会开启 |
| `coalesceMs` | `16` | 后续分片的合并窗口，设为 `0` 逐片转发 |
| `maxPendingBytes` | `8192` | 达到该字节数时提前输出当前缓冲 |

独立 Headless 消费端应按 `attemptId` 在收到 `attempt_reset` 时撤回对应预览，并以 `final.text` 为最终正文。Adapter 的 ACP 消费端会将撤回映射为 `text_correction`。
