# DSH Adapter Invocation 对接指南

AgentRun 通过 `POST /invocations` 发起 DSH 推理、续聊和管理会话。停止当前生成用 `action: "cancel"`，结束 Adapter 内的会话用 `action: "close"`。`action` 是请求体里的操作选择字段，省略时默认执行 `prompt`。

本文适用于 `AGENT_RUNTIME_TYPE=DSH` 的 Adapter HTTP 接口，基于 Adapter 提交 `61fcb04`。示例中的 `BASE_URL` 请替换为联调环境提供的 Adapter 地址。[Adapter 源码](https://github.com/huaweicloud/agentarts-adapter-js/tree/61fcb04144451d1cc36cb448aa0994007ea885e3)

## 1. 请求与 `action`

请求使用 `Content-Type: application/json`。网关入站鉴权按部署环境约定。若部署通过 Agent Identity 解析模型等凭据，网关需在初始化推理请求时透传 `X-HW-AgentGateway-Workload-Access-Token`。凭据完成初始化前，缺少该请求头的推理请求会返回 `401 missing_workload_access_token`。

| `action` | 用途 | 请求字段 |
| --- | --- | --- |
| `prompt` | 发起一轮推理。可省略，也可用 `invoke`、`chat` 或 `run`。 | `prompt` 必填，可用 `input` 或 `message` 作为别名。 |
| `cancel` | 请求取消当前执行的回合。 | `sessionId`，也可通过请求头传入。 |
| `close` | 关闭 Adapter 内的会话，并请求取消正在执行的回合。 | `sessionId`，也可通过请求头传入。 |
| `list` | 列出 DSH 中可恢复的持久化会话。也可用 `list_sessions` 或 `sessions`。 | `cwd` 和 `cursor` 可选。用响应的 `nextCursor` 请求下一页。 |
| `set_config` | 修改已打开会话的模型或 ACP 配置。也可用 `config`。 | `sessionId`，以及需要修改的 `model`、`reasoningEffort` 或 `configOptions`。 |

管理请求直接返回 JSON，无需传 `prompt` 或 `stream`。不识别的 `action` 在提供会话 ID 时返回 `400 invalid_action`。

## 2. 推理与续聊

| 字段 | 说明 |
| --- | --- |
| `sessionId` | AgentRun 用于关联一段对话的会话 ID。Adapter 优先读取请求体，其次读取请求头 `X-Hw-Agentarts-Session-Id`，两者均省略时生成 UUID。若经过有会话路由的网关，请在请求头中带上会话 ID。两处都传时使用相同值。 |
| `stream` | 默认返回 SSE。设置为布尔值 `false` 时，等待回合结束后返回 JSON。 |
| `timeoutMs` | 可选。推理回合的超时毫秒数，使用正整数。省略时使用部署默认值。 |
| `eventId`、`attempt` | 可选。`eventId` 标识同一会话中的一条逻辑请求，每轮新消息用新的 ID。网络重试可沿用原 `eventId` 和相同输入。`attempt` 默认 `1`，仅在上次运行结果为可重试失败时，递增 `attempt` 才会重新执行。已完成的重复请求返回已保存的结果，SSE 不重放增量。 |

同一会话连续调用时复用 `sessionId`。同一个 `sessionId` 的推理回合串行执行。`acpSessionId` 是 DSH 内部会话 ID，显式恢复历史时会用到。`cancel` 和 `close` 使用 AgentRun 的 `sessionId`。`list` 响应中 `sessions[].sessionId` 对应 `acpSessionId`。

### JSON 调用示例

```bash
BASE_URL='http://127.0.0.1:18092'
SESSION_ID='agentrun-demo-001'

curl -sS "$BASE_URL/invocations" \
  -H 'Content-Type: application/json' \
  -H "X-Hw-Agentarts-Session-Id: $SESSION_ID" \
  -d '{"prompt":"请记住本轮的联调代号是 Atlas。","stream":false}'
```

成功返回 HTTP `200`，响应头包含 `X-Hw-Agentarts-Session-Id`。正文读取 `output`，兼容字段 `result` 的值与 `output` 相同。

```json
{
  "output": "好的，本轮的联调代号是 Atlas。",
  "result": "好的，本轮的联调代号是 Atlas。",
  "stopReason": "end_turn",
  "sessionId": "agentrun-demo-001",
  "acpSessionId": "a13dbce2-7626-4dff-887a-d8c0ba2619f6",
  "cwd": "/workspace",
  "thought": ""
}
```

### SSE 续聊示例

```bash
curl -NsS "$BASE_URL/invocations" \
  -H 'Content-Type: application/json' \
  -H "X-Hw-Agentarts-Session-Id: $SESSION_ID" \
  -d '{"action":"prompt","prompt":"刚才的联调代号是什么？","stream":true}'
```

响应为 `text/event-stream`。每帧以 `data:` 携带一个 JSON 对象，帧间用空行分隔。客户端按 JSON 的 `type` 分发事件。

| `type` | 客户端处理 |
| --- | --- |
| `session_ready` | 读取 `sessionId`、`acpSessionId`、`cwd` 和 `reused`。后续如需恢复历史，保存前面三个字段。 |
| `text_delta` | 增量展示时消费 `channel: "message"` 的 `delta`。 |
| `text_correction` | 用该帧的 `text` 更新对应消息。 |
| `run_finished` | 成功终止帧。用 `output` 作为最终答复，并读取 `stopReason`。 |
| `error` | 失败终止帧。读取 `code`、`message`，以及存在时的 `statusCode`。 |

客户端可忽略暂未消费的事件。SSE 建立后，HTTP `200` 只表示流已打开。连接断开且未收到终止帧时，按结果未知处理。

## 3. 中断回合、关闭会话与恢复

### 中断当前回合

原推理仍在执行时，在另一条 HTTP 请求中发送 `cancel`，并使用相同的 `sessionId`。

```bash
curl -sS "$BASE_URL/invocations" \
  -H 'Content-Type: application/json' \
  -H "X-Hw-Agentarts-Session-Id: $SESSION_ID" \
  -d '{"action":"cancel"}'
```

HTTP `200` 返回 `{"cancelled":true,"sessionId":"agentrun-demo-001"}` 表示 Adapter 已向正在执行的回合发出取消请求。`cancelled: false` 表示当时未找到可取消的回合。以原请求的终止结果为准，取消成功时 SSE 返回 `type: "error"`、`code: "cancelled"`，JSON 调用返回 HTTP `499`。取消只针对当时正在执行的回合，排队的请求需要由调用方单独处理。服务满载时，取消请求也可能收到 `503`。

通常可以用原 `sessionId` 继续对话。如果 DSH 未及时响应取消，Adapter 可能关闭该会话来清理执行，之后可按下面的方式尝试恢复。

### 关闭会话与恢复历史

```bash
curl -sS "$BASE_URL/invocations" \
  -H 'Content-Type: application/json' \
  -H "X-Hw-Agentarts-Session-Id: $SESSION_ID" \
  -d '{"action":"close"}'
```

HTTP `200` 返回 `{"closed":true,"sessionId":"agentrun-demo-001"}` 表示已关闭 Adapter 当前持有的会话并移除运行时映射。`closed: false` 表示当前 Adapter 实例找不到该会话。

关闭会话不会删除 DSH 的持久化历史。如果要接回可恢复的历史，在推理请求里带上此前保存的 `acpSessionId` 和原 `cwd`。映射已释放时，仅用原 `sessionId` 发起推理会创建新的 DSH 会话。需要释放 AgentArts 托管沙箱时，使用平台的 `StopRuntimeSession`。交互式 Shell 或 PTY 不在 `/invocations` 的能力范围内。[AgentArts StopRuntimeSession](https://support.huaweicloud.com/api-agentarts/StopRuntimeSession.html)

## 4. 错误与联调检查

| HTTP 状态 | 常见情况 |
| --- | --- |
| `400` | JSON 非法、缺少必填字段、`timeoutMs` 非法或 `action` 不受支持。 |
| `401` | 部署凭据尚待初始化，当前推理请求缺少工作负载令牌。 |
| `404` | 要恢复的历史不可用，或配置操作找不到会话。 |
| `409` | 会话工作目录冲突、恢复目标已在使用，或 `eventId` 与原输入冲突、原请求仍在处理中。 |
| `499` | 回合被取消。对于已经开始的 SSE，用 `error` 帧里的 `cancelled` 判断。 |
| `502` / `504` | DSH 或凭据服务调用失败或超时。 |
| `503` | 服务并发已满、会话排队超时，或部署凭据初始化前调用了 `list`。 |

Adapter 业务错误通常返回 `{"error":{"code":"…","message":"…"}}`。SDK 在 JSON 解析失败或并发已满时可能返回字符串形式的 `error`。已建立的 SSE 通过 `error` 帧报告执行失败。

联调时先用 `GET /ping` 看服务健康状态，再发起一次 JSON 推理，随后用相同会话 ID 发起 SSE 续聊。另开请求验证 `cancel`，检查原流是否收到 `cancelled`。最后调用 `close`，确认会话已经关闭。`/ping` 检查服务整体健康状态，单次推理结果以 JSON 响应或 SSE 终止帧为准。
