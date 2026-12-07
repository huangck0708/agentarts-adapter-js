# AgentArts A2A

通过 AgentArts HTTP 宿主提供 Agent Card、A2A JSON-RPC 和 REST。插件依赖宿主提供的 `agentArtsHost` 服务，使用共享的鉴权、任务存储和会话执行。卸载时调用 SDK 注销整个 A2A 路由组。

`agentarts-adapter prepare-hosted-profile` 将此 bundle 装配到 `agentarts` profile。可以在 profile patch 中对 `dsh-agentarts-a2a` 设置 `disabled: true`，或通过 `config.maxRequests` 配置 HTTP 请求上限。`AGENTARTS_PROTOCOL_PUBLIC_ORIGIN` 控制 Agent Card 的公开地址，默认使用宿主的回环地址和监听端口。挂载需要 SDK 的 `mountA2aHttp()`。
