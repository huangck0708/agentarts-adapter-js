# AgentArts AG-UI

[托管数据面 OpenAPI 草案](managedagent-agui-dataplane-api.yaml)描述 PREFIX_MATCH 网关下的公网路径和 AG-UI 请求及 SSE 事件。

在 AgentArts HTTP 宿主上挂载 `/ag-ui`，把共享 runner 的文本和工具事件转换为 AG-UI SSE。插件依赖宿主提供的 `agentArtsHost` 服务。卸载时调用 SDK 注销路由并等待运行清理。

`agentarts-adapter prepare-hosted-profile` 将此 bundle 装配到 `agentarts` profile。可以在 profile patch 中对 `dsh-agentarts-agui` 设置 `disabled: true`，或通过 `config.maxRequests` 配置 HTTP 请求上限。挂载需要 SDK 的 `registerProtocol()`。
