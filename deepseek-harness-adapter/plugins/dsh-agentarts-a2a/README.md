# AgentArts A2A

[托管数据面 OpenAPI 草案](managedagent-a2a-dataplane-api.yaml)描述 PREFIX_MATCH 网关下的公网路径和 A2A 报文。

网关模式下，`AGENTARTS_PROTOCOL_PUBLIC_ORIGIN` 使用完整公网基址
`https://{gateway_domain}/runtimes/{runtime_name}/invocations`。Agent Card 公布该基址下的
`/a2a` 和 `/a2a/rest`，容器在宿主端口上挂载这两个短路径。

通过 AgentArts HTTP 宿主提供 Agent Card、A2A JSON-RPC 和 REST。插件依赖宿主提供的 `agentArtsHost` 服务，使用共享的鉴权、任务存储和会话执行。卸载时调用 SDK 注销整个 A2A 路由组。

`agentarts-adapter prepare-hosted-profile` 将此 bundle 装配到 `agentarts` profile。可以在 profile patch 中对 `dsh-agentarts-a2a` 设置 `disabled: true`，或通过 `config.maxRequests` 配置 HTTP 请求上限。`AGENTARTS_PROTOCOL_PUBLIC_ORIGIN` 控制 Agent Card 的公开地址，默认使用宿主的回环地址和监听端口。挂载需要 SDK 的 `mountA2aHttp()`。
