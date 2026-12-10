# DeepSeek Harness Adapter — 当前实现说明（ACP 路线）

> 架构权威来源是工作区根目录《架构设计.md》。当前托管调用见 [Managed Chat 对接指南](DSH-Adapter-Invocation-对接指南.md)。

## 当前里程碑

常驻的 `dsh acp` 子进程挂载 AgentArts 记忆、OBS 技能、工具白名单、浏览器沙箱与可观测插件（APM/AOM）。Adapter 将 `agent_metadata` 转成 ACP 配置。

## 代码落点

| 文件 | 职责 |
| --- | --- |
| `shared/src/env.ts` | main 的 ACP env 常量 + dev 的 `ADAPTER_ENV`/`MODEL_ENV` 等常量（已合并） |
| `adapter/src/config.ts` | `agent_metadata` 解析与校验、`buildChildEnv`（memory/skills/凭证/MCP headers）、诊断脱敏 |
| `adapter/src/credential.ts` | `resolveCredentials`：经 identity 服务换模型/记忆/MCP 的 key |
| `adapter/src/acp-config.ts` | **翻译层**：`agent_metadata` → `DSH_ACP_CHILD_ENV` + `DSH_ACP_MODEL` + `DSH_SYSTEM_PROMPT` + `AGENTRUN_ACP_MCP_SERVERS` |
| `adapter/src/patch.ts` + `profile/` | `materializeProfile`：生成 `DSH_HOME/profiles/acp/`（bundles + vendor 依赖落地，指纹未变跳过安装） |
| `adapter/src/ops.ts` | 解析 DSH dump，核对实际加载的插件和配置 |
| `adapter/src/main.ts` | 服务入口：`loadHostedDshConfig()` → `startHostedHarness()` |
| `runtime/`（main） | `AcpClient`（spawn `dsh acp`）、`AcpRuntime`（多 session 复用）、`applyModelConfig`（group 嵌套匹配）、`openSession`（合并部署级 `AGENTRUN_ACP_MCP_SERVERS`） |
| `plugins/dsh-agentarts-memory` | 记忆插件（tool 模式模型主动 search；save 存短期记忆，平台自动提取长期记忆） |
| `plugins/dsh-skill-obs` | OBS 技能插件（下载到 `<AGENTRUN_DIR>/skills`） |
| `plugins/dsh-agentarts-browser` | 浏览器沙箱插件（`agentarts_browser` 驱动云端 Chromium、`agentarts_browser_admin` 管理资源/profile；未配置资源名时不注册工具） |
| `plugins/agentarts-instrumentation-dsh` | 可观测插件（vendor 自上游 release `agentarts-instrumentation-dsh`）：APM/AOM 同名 otel 环境变量经白名单注入 DSH 子进程 |

## 数据流

```text
agent_metadata / env / argv
  → loadAdapterConfig（启动时解析一次，缓存）
  → loadHostedDshConfig
      └─ buildRuntimeConfig
            ├─ DSH_ACP_MODEL / DSH_SYSTEM_PROMPT
            ├─ DSH_ACP_CHILD_ENV（memory/skills/凭证/agent_metadata 原样 JSON）
            └─ AGENTRUN_ACP_MCP_SERVERS（全部 gateway）
  → startHostedHarness
        └─ DshRunner.runTurn（首轮按需使用 WAT 换模型/记忆/MCP 凭证）
            └─ AcpRuntime.runTurn → openSession（复用或新建）
                └─ session/new({cwd, mcpServers}) → session/prompt
                    └─ 插件：记忆 search/save、OBS 技能、MCP 调用
```

详细部署、env 映射、时序图与验证见 [ACP-INTEGRATION.md](ACP-INTEGRATION.md)；部署与验证步骤见 [demo.md](demo.md)。
