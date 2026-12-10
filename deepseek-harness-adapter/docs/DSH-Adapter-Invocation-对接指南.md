# DSH Adapter Managed Chat 对接指南

部署时使用 AgentArts 网关的 `PREFIX_MATCH` 路由模式。公网调用基址为
`https://{gateway_domain}/runtimes/{runtime_name}/invocations`，网关剥离此前缀后将请求转发到容器的同名短路径。
本地可直接将 `BASE_URL` 设为 Adapter 的监听地址。

| 方法 | 基址后的路径 | 响应 |
| --- | --- | --- |
| GET | `/ping` | 健康状态 |
| POST | `/v1/chat/completions` | Managed Chat 命名 SSE |
| POST | `/v1/chat/interrupt` | 控制结果 JSON |
| GET | `/v1/chat/history?page_idx=1` | 一页 `history.message` SSE |

## 发起对话

测试环境使用 `AGENTARTS_PROTOCOL_TOKEN` 配置 Bearer 凭据。新对话和续聊都发送 `query`，并在同一会话内复用
`X-Hw-Agentarts-Session-Id`。当模型凭据需要通过 Agent Identity 解析时，Adapter 从网关请求上下文取得 WAT。

`project_dir` 可以选择部署工作区内的目录。同一会话使用该目录的实际路径，续聊省略 `project_dir` 时沿用已有目录。

```bash
curl -NsS "$BASE_URL/v1/chat/completions" \
  -H "Authorization: Bearer $PROTOCOL_TOKEN" \
  -H "X-Hw-Agentarts-Session-Id: $SESSION_ID" \
  -H "Content-Type: application/json" \
  -d '{"query":"总结这次讨论"}'
```

客户端按 SSE 的 `event` 字段处理文本、工具、状态和终态。Adapter 将 DSH 已确认的正文分段发送为 `chat.delta`，以
`chat.final` 标记成功结束。DSH 只在轮次末尾确认正文时，正文也在轮次末尾分段发送。

收到 `chat.ask_user_question` 时，本次 SSE 正常结束。
持有同一个会话头，取该问题的 `request_id` 和 `source`，再发起一次 `completions`。下面的选项文本要使用实际返回的值。

```json
{
  "request_id": "<问题事件中的 request_id>",
  "source": "permission_interrupt",
  "status": "answered",
  "answers": [{ "selected_options": ["Reject"] }]
}
```

## 控制和读历史

使用同一会话头向 `POST /v1/chat/interrupt` 发送 `{"intent":"cancel"}`。成功取消时，仍在读取的原 SSE
以 `chat.interrupt_result` 收尾。控制结果的 `ok` 表示执行是否真的取消。

`GET /v1/chat/history?page_idx=N` 按会话从新到旧返回消息，每页 50 条。末帧的
`status: "done"` 标记本页结束，`total_pages` 用于判断是否继续查询。

## 事件与轮次控制

新轮次可以用 `skills` 选择当前工作区已配置、允许用户调用的技能。
Managed Chat 可接收工具权限审批、Agent 反问和操作确认。同一轮内每次问题都有独立的恢复 ID，
回答时使用最新问题的 `data.request_id` 和 `source`。问题帧的 SSE `id` 与恢复后普通事件的
`data.request_id` 仍关联原轮次。`web.response` 是网关确认帧，直连容器时从首个业务事件开始读取。

- 发出 `pause` 后，当前模型调用和该步骤的工具先收尾。收到 `chat.invocation_paused` 后，原 SSE 仍连接并继续心跳。
  用同一会话调用 `resume` 后，继续从原 SSE 读事件。
- `supplement` 结束当前执行，原流发出 `chat.interrupt_result` 后关闭，并保存当前 Todo。
  随后用同一会话调用 `completions`，在 `query` 中传入补充内容。新轮次读取原会话上下文和保留的 Todo。
- `cancel` 关闭原流并清除当前 Todo。工具审批期间使用原有回答入口，或用 `cancel` 结束当前轮次。
- DSH 提供模型用量时，发送 `chat.usage_metadata` 和 `chat.usage_summary` 并写入分页历史。
  缓存、推理用量等可选字段取自 DSH 提供的计数。

历史读取本协议记录的消息。旧协议的会话记录需要有可信的身份与会话绑定后才能迁入。

A2A 和 AG-UI 继续使用原生协议。同一个宿主端口处理 Agent Card、`/a2a`、`/a2a/rest` 和 `/ag-ui`。
托管 A2A 的 `AGENTARTS_PROTOCOL_PUBLIC_ORIGIN` 填写包含运行时 `/invocations` 前缀的公网基址。

- [A2A 网关接口](../plugins/dsh-agentarts-a2a/managedagent-a2a-dataplane-api.yaml)
- [AG-UI 网关接口](../plugins/dsh-agentarts-agui/managedagent-agui-dataplane-api.yaml)
