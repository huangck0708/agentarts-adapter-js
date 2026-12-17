# dsh-agentarts-knowledge-base 详细说明

## 1. 平台下发的知识库清单

平台在 `agent_metadata.knowledge_config` 里下发知识库清单，适配器原样以 `DSH_KNOWLEDGE_BASE_CONFIG`
（JSON 数组）转发给 DSH 子进程，插件按同一格式解析：

```json
[{ "id": "123", "name": "旅游指导手册", "auth_type": "IAM",
   "endpoint": "https://agentarts.cn-north-4.myhuaweicloud.com",
   "search_config": { "top_k": 5, "min_score": 0.5, "rerank": false } }]
```

| 字段 | 类型 | 说明 |
|---|---|---|
| `id` | string | 知识库 ID，进请求路径 `knowledge_base_id` |
| `name` | string | 名称，写进工具描述 |
| `auth_type` | string | 鉴权类型，平台当前只支持 `IAM`（大小写不敏感） |
| `endpoint` | string | 该 region 的数据面地址（同一 region 所有用户相同） |
| `search_config.top_k` | integer | 该知识库的默认返回条数（1-1000） |
| `search_config.min_score` | number | 该知识库的默认相似度阈值（0-1） |
| `search_config.rerank` | boolean | 该知识库是否默认开启重排序 |

缺 `id` 的条目会被丢弃；`name` 缺省取 `id`；`search_config` 缺省时用内置默认值
（`top_k` 5、`min_score` 0.5、`rerank` false）；`top_k` / `min_score` 会被夹到接口允许的区间。

## 2. 配置来源

1. 环境变量 `DSH_KNOWLEDGE_BASE_CONFIG`（平台经适配器转发；本地运行可直接导出）
2. bundle patch 行的 `knowledgeBases`

知识库清单整份取用，不做逐条合并。`DSH_KNOWLEDGE_BASE_ENABLED` 与 `DSH_KNOWLEDGE_BASE_TIMEOUT_MS` 各自按“环境变量优先于 bundle patch 行，再次为内置默认值”取值。

## 3. IAM 鉴权

`src/iam-auth.js` 是知识库检索接口的鉴权入口。签名凭据的来源与 `dsh-agentarts-skill` 访问 OBS 相同
（AgentArts SDK 的 `createCredential()` 凭据链），签名使用 SDK 的 V11 签名器（`createV11Signer()`）：

- **凭据来源**：AgentArts SDK 的凭据链 `createCredential()`，依次是 `HUAWEICLOUD_SDK_AK` /
  `HUAWEICLOUD_SDK_SK` / `HUAWEICLOUD_SDK_SECURITY_TOKEN` 环境变量、`~/.huaweicloud/credentials`、
  AgentArts 运行时的元数据服务。在运行时里，元数据服务返回运行时委托的临时凭据，无需配置；
- **每次请求重新获取**：临时凭据有有效期，插件不缓存凭据；
- **签名算法**：`V11-HMAC-SHA256`，数据面已不再接受 `SDK-HMAC-SHA256`。`authorize(request)` 用凭据链
  返回的 AK/SK 与请求的 region 调 SDK 的 `@huaweicloud/agentarts-sdk/sdk/utils/signer-v11`，
  签名与平台自身一致，插件不实现签名算法；凭据范围是 `<日期>/<region>/apic`，请求体以
  `UNSIGNED-PAYLOAD` 标记、不参与签名；
- **region 来源**：`endpoint` 主机名里的 region（请求实际到达、数据面校验的区域）> 部署侧导出的 `HUAWEICLOUD_SDK_REGION`（仅当 endpoint 不含 region 时回退）；都没有时插件不注册工具，
  日志说明缺 region；
- 请求头包含 `Authorization`
  （`V11-HMAC-SHA256 Credential=<AK>/<日期>/<region>/apic, SignedHeaders=…, Signature=…`）、
  `X-Sdk-Date`、`host`、`X-Sdk-Content-Sha256: UNSIGNED-PAYLOAD`、`X-Client-Request-ID`，
  使用临时凭据时另有 `X-Security-Token`；
- 取不到凭据或 SDK 无法加载时，调用以 `GatewayError('auth')` 失败，插件保持挂载。

## 4. 工具

插件注册**一个**工具 `knowledge_query`，检索哪个知识库由参数 `knowledge_base` 指定：

| 参数 | 必填 | 说明 |
|---|---|---|
| `knowledge_base` | 是 | 知识库 id，取值被限制在平台下发的 id 集合内 |
| `query` | 是 | 检索内容，1-2048 字符 |
| `top_k` / `min_score` / `rerank` | 否 | 不填时用该知识库在平台配置的默认值 |

工具描述里列出可检索的知识库（id 与名称），模型据此选择。执行时按 id 找到对应的数据面客户端，
并套用该知识库的搜索默认值；id 不在清单里时调用以明确的错误失败。

工具列表不随知识库数量增长。

## 5. 对接的 API 接口

| 项目 | 值 |
| --- | --- |
| 接口路径 | `POST /v1/core/knowledge-bases/{knowledge_base_id}/search` |
| 操作 ID | `SearchCoreKnowledgeBase` |
| 鉴权 | AK/SK 签名：`V11-HMAC-SHA256`（region 进凭据范围），使用临时凭据时附带 `X-Security-Token` |
| Content-Type | `application/json` |

请求体：

| 字段 | 类型 | 必填 | 来源 | 说明 |
|---|---|---|---|---|
| `query` | string | 是 | 模型传入 | 自然语言检索内容，1-2048 字符 |
| `top_k` | integer | 否 | 模型传入或该知识库的 `search_config.top_k` | 返回前 K 个结果（1-1000） |
| `min_score` | number | 否 | 模型传入或该知识库的 `search_config.min_score` | 最小相似度阈值（0-1） |
| `rerank` | boolean | 否 | 模型传入或该知识库的 `search_config.rerank` | 是否开启重排序 |

响应体：

| 字段 | 类型 | 说明 |
|---|---|---|
| `total` | integer | 命中结果总数（0-65535） |
| `search_result_list` | array | 命中文档列表 |

每条文档（`CoreKnowledgeBaseChatReferenceInfo`）：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `doc_id` | string | 是 | 文档 ID（1-64 字符） |
| `chunk_id` | string | 是 | 分片 ID |
| `title` | string | 是 | 文档标题 |
| `chunk_text` | string | 是 | 文本内容 |
| `score` | number | 是 | 相似度评分（ES 打分，0-10000） |
| `subtitle` | string | 否 | 文档子标题 |
| `category` | string | 否 | 文档目录（叶子节点） |
| `tags` | string[] | 否 | 文档标签列表（最多 250 个） |
| `doc_type` | string | 否 | 文档类型：`doc`（文档）或 `faq`（问答） |
| `update_date_time` | string | 否 | 更新时间 |
| `file_path` | string | 否 | 文档归档路径 |
| `repo_id` | string | 否 | 知识库标识 |
| `image_ids` | string[] | 否 | 切片中图片 ID 列表（最多 100 个） |
| `image_paths` | string[] | 否 | 切片中图片访问路径列表（最多 100 个） |

错误响应：

| HTTP 状态码 | 错误码 | 说明 |
|---|---|---|
| 400 | `AgentArts.05010001` | 请求参数错误 |
| 401 | `AgentArts.05010002` | 鉴权失败 |
| 403 | `AgentArts.05010002` | 权限不足（响应体带 IAM5 的 `coded_authorization_message`） |
| 404 | `AgentArts.05010003` | 资源不存在 |
| 500 | `AgentArts.05010005` | 服务内部错误 |

## 6. 已知限制

- **签名凭据的权限**：用于签名的凭据来自 SDK 凭据链，在运行时里即运行时委托的临时凭据，它需要有权
  调用知识库检索接口。运行时委托的推荐策略不包含知识库权限，权限不足时接口返回 403，需要给运行时委托
  附加相应权限。
- 取凭据与检索共用同一个时限：时限从取凭据开始计时，超时或取消后调用立即返回，不再发出检索请求；
  进行中的取凭据请求无法中止，会在后台结束。
- 接口只支持单个知识库 ID；一次调用只检索一个知识库。
- 检索结果不含图片内容本身：`image_ids` 与 `image_paths` 仅随结果返回，插件不做下载。
- `min_score` 由服务端在 `top_k` 截断之后应用，因此高 `top_k` 与高 `min_score` 组合的实际命中数可能少于 `top_k`。
- `score` 的取值范围在接口文档中记为 0-10000（ES 打分），而响应示例为 0.95；
  插件按原样透传并展示该值，`min_score` 的实际过滤效果以服务端返回为准。
