# @agentarts/dsh-agentarts-knowledge-base

DSH（DeepSeek Harness）知识库检索插件：按平台下发的知识库清单注册 `knowledge_query` 工具，模型按需检索华为云 **AgentArts** 知识库。

## 功能

- 模型按需调用，通过自然语言检索知识库文档
- 平台下发多个知识库时只注册一个 `knowledge_query` 工具，由参数 `knowledge_base` 选择知识库，描述里列出各知识库名称
- 支持相似度过滤（`min_score`）、结果数量控制（`top_k`）、重排序（`rerank`），默认值按知识库下发
- 注册系统提示引导，告知模型何时使用知识库
- 配置优先级：环境变量 > bundle patch 行 > 内置默认值
- 优雅降级：没有配置知识库时插件保持挂载但不注册任何工具，不阻塞会话

## 特性

- **无需构建**：纯 JavaScript，无需 TypeScript 编译；只依赖 AgentArts SDK（凭据与签名）
- **检索请求自包含**：检索请求直接调用 AgentArts OpenAPI，不经官方 SDK 的客户端
- **平台格式即事实来源**：适配器把 `agent_metadata.knowledge_config` 原样转发，插件按同一格式解析

## 安装

适配器部署会自动 vendor 本插件，无需单独安装：`adapter/src/patch.ts` 的 `HOST_PLUGINS`
把它复制进 profile 的 `vendor/` 与 `node_modules/`；`profile/package.json` 的 `dsh.profile.bundles`
登记该 bundle，`materializeProfile` 核对两者一致。

独立安装 DSH 时，在 **Plugins → Add plugin** 里选择本目录
（`deepseek-harness-adapter/plugins/dsh-agentarts-knowledge-base`）即可，无需构建步骤。

## 配置

### 平台下发格式

平台在 `agent_metadata.knowledge_config` 里下发知识库清单，适配器原样以 `DSH_KNOWLEDGE_BASE_CONFIG`
（JSON 数组）转发给子进程，插件按同一格式解析：

```json
[{ "id": "123", "name": "旅游指导手册", "auth_type": "IAM",
   "endpoint": "https://agentarts.cn-north-4.myhuaweicloud.com",
   "search_config": { "top_k": 5, "min_score": 0.5, "rerank": false } }]
```

| 字段 | 说明 |
|---|---|
| `id` | 知识库 ID，进请求路径 `knowledge_base_id` |
| `name` | 名称，写进工具描述，模型据此区分知识库 |
| `auth_type` | 鉴权类型，平台当前只支持 `IAM`（大小写不敏感） |
| `endpoint` | 该 region 的数据面地址（同一 region 所有用户相同） |
| `search_config` | 该知识库的检索默认值（`top_k` / `min_score` / `rerank`） |

清单里不包含鉴权信息：签名凭据由 AgentArts SDK 的凭据链提供，请求用 `V11-HMAC-SHA256` 签名，
见下文“IAM 鉴权”。

### 环境变量

| 变量 | 必填 | 说明 |
|---|---|---|
| `DSH_KNOWLEDGE_BASE_CONFIG` | 是 | 平台下发的知识库清单（JSON 数组）；未配置时插件不注册工具 |
| `DSH_KNOWLEDGE_BASE_ENABLED` | 否 | 总开关（`true`/`false`，默认 `true`） |
| `DSH_KNOWLEDGE_BASE_TIMEOUT_MS` | 否 | 请求时限（毫秒，默认 `15000`，取值限制在 100 到 120000 之间） |
| `HUAWEICLOUD_SDK_AK` / `HUAWEICLOUD_SDK_SK` / `HUAWEICLOUD_SDK_SECURITY_TOKEN` | 否 | 签名凭据，仅在本地运行时需要。在 AgentArts 运行时里无需设置，凭据来自元数据服务 |
| `HUAWEICLOUD_SDK_REGION` | 否 | 签名用的 region，仅当 `endpoint` 主机名不含 region 时回退使用 |

### 本地运行

本地运行（不经过平台下发）时，把同样的结构放进环境变量，并按 AgentArts SDK 的方式提供签名凭据
（与 `dsh-agentarts-skill` 相同）：

```bash
export DSH_KNOWLEDGE_BASE_CONFIG='[{"id":"123","name":"旅游指导手册","auth_type":"IAM","endpoint":"https://agentarts.cn-north-4.myhuaweicloud.com","search_config":{"top_k":5,"min_score":0.5,"rerank":false}}]'
export HUAWEICLOUD_SDK_AK='...'
export HUAWEICLOUD_SDK_SK='...'
```

### 配置优先级

`DSH_KNOWLEDGE_BASE_CONFIG`（平台或环境变量）> bundle patch 行。知识库清单是整份取用，不做逐条合并。

### 工具

插件注册**一个**工具 `knowledge_query`，检索哪个知识库由参数 `knowledge_base` 指定：

| 参数 | 必填 | 说明 |
|---|---|---|
| `knowledge_base` | 是 | 知识库 id（取值来自平台下发的清单） |
| `query` | 是 | 检索内容，1-2048 字符 |
| `top_k` / `min_score` / `rerank` | 否 | 不填时用该知识库在平台配置的默认值 |

工具描述里列出可检索的知识库（id 与名称），模型据此选择；参数取值被限制在平台下发的 id 集合内，
模型不会拿到一个不存在的知识库。工具列表不随知识库数量增长。

### IAM 鉴权

知识库检索接口是 IAM 保护的，请求用 AK/SK 签名。签名凭据的来源与 `dsh-agentarts-skill` 访问 OBS 相同
（AgentArts SDK 的 `createCredential()` 凭据链），签名使用 SDK 的 V11 签名器（`createV11Signer()`）：

- **凭据来源**：直接使用 AgentArts SDK 的凭据链（`createCredential()`），依次从 `HUAWEICLOUD_SDK_*`
  环境变量、`~/.huaweicloud/credentials`、AgentArts 运行时的元数据服务获取。在运行时里取得的是
  运行时委托的临时凭据，无需配置。
- **每次请求重新获取**：临时凭据有有效期，插件不缓存凭据，每次检索都重新走一遍凭据链。
- **签名算法**：`V11-HMAC-SHA256`，数据面已不再接受 `SDK-HMAC-SHA256`。签名器直接用 AgentArts SDK 的
  `@huaweicloud/agentarts-sdk/sdk/utils/signer-v11`，产出的签名与平台自身一致，插件不重复实现签名算法。
  凭据范围是 `<日期>/<region>/apic`，请求体以 `UNSIGNED-PAYLOAD` 标记、不参与签名。
- **region 来源**：优先取 `endpoint` 主机名里的 region
  （`agentarts.cn-north-4.myhuaweicloud.com` 即 `cn-north-4`，是请求实际到达、数据面校验的区域）；
  主机名不含 region 时回退到部署侧导出的 `HUAWEICLOUD_SDK_REGION`（与 `AGENT_DOMAIN_ID` 同为环境变量）。
  两者都没有时插件保持挂载但不注册工具，日志说明缺 region：签错 region 的请求会被服务端拒绝。
- **权限要求**：用于签名的凭据需要有权调用知识库检索接口，权限不足时接口返回 403。
- **缺少凭据时**：工具调用失败，并提示通过 SDK 凭据链或 `HUAWEICLOUD_SDK_AK`/`HUAWEICLOUD_SDK_SK`
  提供凭据。
- **未配置知识库时**：插件保持挂载但不注册工具，日志说明原因。
- **时限**：取凭据与检索共用同一个时限（`DSH_KNOWLEDGE_BASE_TIMEOUT_MS`）。时限从取凭据开始计时，
  超时或取消后调用立即返回，不再发出检索请求；进行中的取凭据请求无法中止，会在后台结束。

请求头：SDK 签名器产出 `Authorization`
（`V11-HMAC-SHA256 Credential=<AK>/<日期>/<region>/apic, SignedHeaders=…, Signature=…`）与
`X-Sdk-Date`；插件在签名前加入 `host`、`X-Sdk-Content-Sha256: UNSIGNED-PAYLOAD`、
`X-Client-Request-ID`，凭据带临时令牌时另有 `X-Security-Token`。

## 接口对接

本插件对接华为云 AgentArts 知识库检索接口：

- **接口路径**: `POST /v1/core/knowledge-bases/{knowledge_base_id}/search`
- **操作 ID**: `SearchCoreKnowledgeBase`
- **鉴权**: AK/SK（取自 AgentArts SDK 凭据链）+ V11-HMAC-SHA256 签名（region 进凭据范围）

请求体与响应字段的完整说明见 [docs/DETAIL.md](docs/DETAIL.md)。

## 仓库结构

```
├── index.js                # 插件入口
├── src/
│   ├── config.js           # 配置解析（环境变量 > bundle patch 行 > 默认值）
│   ├── iam-auth.js         # IAM 鉴权（SDK 凭据链 + V11-HMAC-SHA256 签名）
│   ├── gateway.js          # HTTP 客户端（AgentArts OpenAPI）
│   ├── tools.js            # 工具注册（一个工具，按参数选知识库）
│   └── log.js              # 日志工具
├── cordis.patch.yml        # DSH bundle 补丁
├── docs/DETAIL.md          # 接口契约与已知限制
├── locale/{en,zh}.json     # 插件管理器元数据
├── icon.svg                # 插件图标
└── package.json
```

## 数据流

```
模型决定调用 knowledge_query
    │
    ▼
DSH 工具管线 (pre-execute → execute → post-execute)
    │
    ▼
插件 execute() → 从 SDK 凭据链取签名凭据 → 签名
    │
    ▼
POST /v1/core/knowledge-bases/{id}/search
    │                 { query, top_k, min_score, rerank }
    ▼
知识库 API 返回 search_result_list
    │
    ▼
output.render() → 格式化文本 → 模型接收
```

## 隐私

本插件会把模型查询的 `query` 文本和知识库返回的文档内容通过 DSH 工具管线传递。如果会话中可能包含敏感信息，请注意查询内容的敏感性。

## License

MIT
