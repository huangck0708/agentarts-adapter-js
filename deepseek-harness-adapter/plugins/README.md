# plugins

插件目录：每个插件独占一个子目录，由插件开发者自行创建，例如 `plugins/my-plugin/`。

子目录内部结构（src、test 等）由各插件自行约定，仓库不预置公共骨架。

当前插件：

| 目录 | 包名 | 职责 |
| --- | --- | --- |
| `dsh-agentarts-memory/` | `@agentarts/dsh-agentarts-memory` | AgentArts 记忆：召回、工具、自动采集 |
| `dsh-skill-obs/` | `@agentarts/dsh-skill-obs` | OBS 技能 Provider：`skills_config` 元数据目录与按需下载，兼容旧版全量下载 |
| `dsh-agentarts-tool-policy/` | `@agentarts/dsh-agentarts-tool-policy` | 按 `allowed_tools` 收窄可见工具 |
| `dsh-agentarts-browser/` | `@agentarts/dsh-agentarts-browser` | AgentArts 浏览器沙箱：会话驱动、页面操作、截图、资源/profile 管理 |
| `dsh-agentarts-knowledge-base/` | `@agentarts/dsh-agentarts-knowledge-base` | AgentArts 知识库检索：`knowledge_query` 工具，按语义相似度检索文档片段 |
| `agentarts-instrumentation-dsh/` | `agentarts-instrumentation-dsh` | AgentArts 可观测（APM/AOM）；vendor 自上游 release，env 优先配置 |
| [dsh-agentarts-assistant-stream/](dsh-agentarts-assistant-stream/README.md) | `@agentarts/dsh-agentarts-assistant-stream` | ACP 与 Headless 的实时助手预览 |
| [dsh-agentarts-task-optimizer/](dsh-agentarts-task-optimizer/README.md) | `@agentarts/dsh-agentarts-task-optimizer` | 按模型能力筛选工具，可选批处理提示 |
| [dsh-agentarts-session-checkpoint-policy/](dsh-agentarts-session-checkpoint-policy/README.md) | `@agentarts/dsh-agentarts-session-checkpoint-policy` | 按会话事件和工具类型安排检查点 |
| [dsh-agentarts-session-persistence-jsonl/](dsh-agentarts-session-persistence-jsonl/README.md) | `@agentarts/dsh-agentarts-session-persistence-jsonl` | 优化 JSONL/Zstd 会话写入 |
| [dsh-agentarts-a2a/](dsh-agentarts-a2a/README.md) | `@agentarts/dsh-agentarts-a2a` | AgentArts 主端口的 A2A Agent Card、JSON-RPC 和 REST |
| [dsh-agentarts-agui/](dsh-agentarts-agui/README.md) | `@agentarts/dsh-agentarts-agui` | AgentArts 主端口的 `/ag-ui` SSE |

`agentarts-adapter prepare-hosted-profile` 将 A2A 和 AG-UI bundle 装配到 `agentarts` HTTP profile。HTTP 宿主提供两者所需的 `agentArtsHost` 服务。

`adapter/src/patch.ts` 的 `HOST_PLUGINS` 把 ACP 插件的运行文件复制到 profile 的
`vendor/` 与 `node_modules/`，并登记进 `profile/package.json` 的 `dsh.profile.bundles`，
因此 DSH 加载 profile 时无需从 npm 安装插件。

`DSH_CLOUD_PERF` 可按需装配四个性能 bundle。它们按 DSH `0.2.2-rc.3` 构建，保留上游 MIT 许可证。[适配器启用说明](../README.md#dsh-性能-bundle) · [上游提交 a54a40f](https://github.com/duhenglucky/deepseek-harness/commit/a54a40f2c6dd08419539bfa2f5aca1e34aab43a7)
