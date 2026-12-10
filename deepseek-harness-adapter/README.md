# agentarts-harness-adapter

华为云 AgentArts 平台上托管 DeepSeek Harness（DSH）的适配层（pnpm monorepo）。

托管入口使用 ACP 驱动 DSH，并在一个 HTTP 宿主上挂载 Managed Chat、A2A 和 AG-UI。

## 目录结构

```text
deepseek-harness-adapter/
├── shared/     # env 键、公共类型
├── adapter/    # config、patch、recall、ops、scheduler、demo CLI
├── plugins/    # DSH Host 插件集合（每个插件一个独立目录）
│   ├── dsh-agentarts-memory/           # AgentArts 记忆：召回、工具、自动采集
│   ├── dsh-skill-obs/                  # OBS 技能：下载到 <AGENTRUN_DIR>/skills
│   ├── dsh-agentarts-browser/          # AgentArts 浏览器沙箱：页面操作、截图、资源管理
│   ├── dsh-agentarts-knowledge-base/   # AgentArts 知识库检索：knowledge_query 工具
│   └── agentarts-instrumentation-dsh/  # AgentArts 可观测（APM/AOM）：vendor 自上游 release，env 优先配置
├── helper/     # 12/30 工具沙箱 helper
├── precheck/   # 装包扫描
├── profile/    # agentrun 三件套模板（base + ACP + memory）
├── scripts/    # demo、render-check、smoke、child-probe
└── docs/       # 实现、验收和未确定项
```

## 环境要求

- Node.js `^24.22.3 || >=26.13.1`，DSH `0.2.2-rc.3`。
- pnpm 12.21.0。
- 验收 DSH 启动时需要可用的 DSH CLI；详见 demo 文档。

## 开发与验证

AgentArts SDK 和 Managed Chat、A2A、AG-UI 协议包统一使用 npm 发布版本 `0.0.11`。

托管入口在同一端口提供 `/ping`、Managed Chat、A2A 和 AG-UI。预览环境使用
`AGENTARTS_PROTOCOL_TOKEN` 配置 Bearer 凭据。A2A 通过网关部署时，将
`AGENTARTS_PROTOCOL_PUBLIC_ORIGIN` 配置为完整公网基址
`https://{gateway_domain}/runtimes/{runtime_name}/invocations`。

Managed Chat 支持新对话、单轮技能选择、工具审批、Agent 反问、操作确认、取消、步骤边界上的暂停与继续、
补充输入时保留 Todo，以及用量与分页历史。托管进程启动 ACP 时自动加载
[`dsh-agentarts-turn-control`](plugins/dsh-agentarts-turn-control)。
同一轮内每次反问或审批都有独立的恢复 ID。

```bash
pnpm install --frozen-lockfile
pnpm test        # 构建并运行全量测试
pnpm build       # 构建各包到 dist/
```

npm 安装验收在独立目录从 registry 解析依赖。

```bash
pnpm pack:npm
node scripts/verify-npm.mjs dist/npm/huaweicloud-agentarts-adapter-js-0.0.1.tgz
```

快速入口：

```bash
# 真实 DSH --dump-config + 同 env/stdin 子进程探针（不需要模型 key）
node scripts/demo.mjs --dsh-command node --dsh-arg /absolute/path/to/dsh/lib/bin.js

# 只校验 DSH 组合
node scripts/render-check.mjs --dsh-command node --dsh-arg /absolute/path/to/dsh/lib/bin.js

# 用本地前缀转发和模拟 ACP 验证 HTTP 入口
pnpm smoke

# 构建后用真实 DSH CLI 和本地模拟模型验证 ACP 会话恢复和工具审批
node scripts/smoke-acp.mjs /absolute/path/to/dsh/lib/bin.js
```

完整的配置说明、Windows 示例、无 key mock、Session 恢复和输出解释见 [docs/demo.md](docs/demo.md)。本次实现自行处理的不确定项见 [docs/open-questions.md](docs/open-questions.md)。

## 约定

- pnpm workspace、TypeScript（NodeNext）、vitest、prettier。
- 不修改 DSH 源码；通过 profile 三件套和 patch 装配。
- 子进程使用白名单环境变量并通过 stdio JSON-RPC 接收 ACP 请求。记忆插件在 DSH 内召回。
- agentarts-instrumentation-dsh 的可观测配置（APM/AOM）优先走环境变量：适配层侧用大写命名（`INSTRUMENTATION_ENV`，也接受插件的小写同名写法），注入 DSH 子进程时归一化为插件要求的小写键名；离线场景可用插件自带 configure 脚本写 `config.json`。
- MCP 只支持 `streamable-http`，拒绝 SSE 和 stdio。

## DSH 性能 bundle

`DSH_CLOUD_PERF` 接受逗号分隔的 `stream,tools,checkpoint,persistence`。例如在执行 `agentarts-adapter prepare-profile` 和 `agentarts-adapter start` 时都设为 `stream,tools,checkpoint`。未设置时使用现有 profile 组合。更改选择后重新准备 profile 再启动。

- `stream` 通过 ACP JSON-RPC 传输助手预览。设置 `DSH_ACP_TOKEN_STREAM=0` 可关闭预览。[流式插件](plugins/dsh-agentarts-assistant-stream/README.md)
- `tools` 根据模型输入模态隐藏不可用的图像工具。自定义多模态模型可在 `model_config.input_modalities` 声明 `["text", "image"]`。[任务优化插件](plugins/dsh-agentarts-task-optimizer/README.md)
- `checkpoint` 合并只读工具的检查点。有待持久化事件时，模型请求和写类工具仍要在派发前完成刷盘。[检查点插件](plugins/dsh-agentarts-session-checkpoint-policy/README.md)
- `persistence` 使用相同的 `AGENTRUN_DIR/sessions` 路径和 Zstd 格式，优化 Linux 上新建普通会话的写入。[持久化插件](plugins/dsh-agentarts-session-persistence-jsonl/README.md)

WebSocket 客户端收到 `attempt_reset` 时应撤回相应 `attemptId` 的预览，以 `final.text` 为最终正文。
