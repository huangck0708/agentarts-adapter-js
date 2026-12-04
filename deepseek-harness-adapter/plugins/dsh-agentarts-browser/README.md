# @agentarts/dsh-agentarts-browser

把华为云 AgentArts 的浏览器沙箱（Browser sandbox）接成 DeepSeek Harness 的两个工具，让 DSH agent 直接操作云端 Chromium：打开网页、点击、输入、读取页面信息、截图，并把截图作为图片返回给模型。浏览器接口对齐 `agentarts-sdk-js` 的 `@huaweicloud/agentarts-sdk/sdk/tools/browser`（`Browser` / `BrowserSession`），每个动作与 SDK 方法一一对应。

插件不 import 任何 `@deepseek-ai/*` 包；SDK 在第一次调用时才解析，因此它既能被 Adapter vendored 进 `agentrun` profile，也能作为 bundle 装进任意 profile。

## 1. 两个工具

### 1.1 `agentarts_browser`：驱动浏览器

| action | 对应 SDK 方法 | 说明 |
| --- | --- | --- |
| `start` / `stop` / `status` | `Browser.startSession` / `stopSession` / `getSession` | 显式管理会话（多数情况下不必手动 `start`） |
| `navigate` | `Browser.navigate` | 打开 URL，返回重定向后的落地地址 |
| `click` / `move` / `drag` | `mouseClick` / `mouseMove` / `mouseDrag` | 坐标操作（CSS 像素，`(0,0)` 为视口左上角） |
| `scroll` | `mouseScroll` | 滚轮 |
| `key` / `type` / `shortcut` | `keyPress` / `keyType` / `keyShortcut` | 按键、输入文本、组合键 |
| `back` / `forward` / `refresh` | `goBack` / `goForward` / `refresh` | 历史与刷新 |
| `page` | `getPageInfo` | URL、标题、当前标签 |
| `screenshot` | `screenshot` | 视口/整页截图，默认作为图片返回 |
| `wait` | `wait` | 等待 0.1–30 秒 |
| `tabs` / `switch_tab` / `close_tab` / `new_tab` | `listTabs` / `switchTab` / `closeTab` / `newTab` | 标签管理 |
| `take_control` / `release_control` | `takeControl` / `releaseControl` | 人工接管 / 交还自动化（会话级 stream 开关） |
| `save_profile` | `Browser.saveProfile` | 把当前 cookie/存储写进 profile |

### 1.2 `agentarts_browser_admin`：管理资源

| action | 对应 SDK 方法 | 说明 |
| --- | --- | --- |
| `list` / `get` | `listBrowsers` / `getBrowser` | 找浏览器资源名或 ID |
| `create` | `createBrowser` | `authType=api_key` 时必须给 `apiKeyName` |
| `delete` | `deleteBrowser` | 必须传 `confirm=true` |
| `profiles` / `get_profile` | `listBrowserProfiles` / `getBrowserProfile` | 保存态 profile |
| `create_profile` / `delete_profile` | `createBrowserProfile` / `deleteBrowserProfile` | 删除同样必须 `confirm=true` |

两个工具都只有 `text`（以及可选 `image`）一种输出：不会把 base64 倒给模型，截图走 DSH 的附件服务。

## 2. 启用

插件默认 `enabled: auto`：**没有配置浏览器资源时完全不注册工具**，这样被 profile 无条件挂载也不会污染无关会话。三种开关：

| `enabled` | 行为 |
| --- | --- |
| `auto`（默认） | 配了 `DSH_AGENTARTS_BROWSER_NAME`（或行内 `browserName`）就激活，否则只打一行 `inactive — …` 日志 |
| `true` | 即使没有资源名也注册工具，便于先 `agentarts_browser_admin action=list` 找资源 |
| `false` | 永不激活 |

配置来源：**环境变量优先，`cordis.patch.yml` 行内 `config` 作为本地兜底**（与 `dsh-agentarts-memory` 一致）。Adapter 把 `DSH_AGENTARTS_BROWSER_*`、`HUAWEICLOUD_SDK_BROWSER_API_KEY`、`AGENTARTS_SDK_PATH` 透传给 DSH 子进程，因此部署侧只需设置环境变量：

```bash
HUAWEICLOUD_SDK_AK=...
HUAWEICLOUD_SDK_SK=...
HUAWEICLOUD_SDK_REGION=cn-southwest-2
DSH_AGENTARTS_BROWSER_NAME=browser-wj-01
# API_KEY 认证（资源 auth_type=API_KEY）：
DSH_AGENTARTS_BROWSER_API_KEY=<该资源 api_key_name 对应的 key>
# 或者用 AK/SK 直接给数据面签名：
# DSH_AGENTARTS_BROWSER_AUTH_TYPE=IAM
```

## 3. 认证与端点

| 环节 | 认证方式 | 需要的配置 |
| --- | --- | --- |
| 控制面（资源 / profile / 建会话 / access_endpoint） | AK/SK 签名（V11），凭据由 SDK 的 `createCredential` 链解析 | 环境变量 `HUAWEICLOUD_SDK_AK`/`HUAWEICLOUD_SDK_SK`、`~/.huaweicloud/credentials` 或实例元数据，三者任一；region 另配 |
| 数据面（会话动作） | `API_KEY`：`Authorization: Bearer <key>` | `DSH_AGENTARTS_BROWSER_API_KEY`（或 `HUAWEICLOUD_SDK_BROWSER_API_KEY`），且必须是该资源 `api_key_name` 背后的 key |
| 数据面（会话动作） | `IAM`：AK/SK V11 签名 | AK/SK（同样走 SDK 凭据链）；资源侧需允许 |

**凭据链与预检**：插件不预先检查环境变量里的 AK/SK——控制面凭据由 SDK 的凭据链解析（环境变量 → `~/.huaweicloud/credentials` → 实例元数据），因此 ECS agency / OIDC 部署同样可用；缺凭据时原样透传 SDK 的 `CredentialError`（自带三种配置指引）。配置了 `DSH_AGENTARTS_BROWSER_DATA_ENDPOINT` 时建会话完全不调控制面，连 AK/SK 都可以没有。

**端点自动发现**：控制面 `listBrowsers` / `getBrowser` 返回的 `access_endpoint`（形如 `defaultgw-xxxx.cn-southwest-2.huaweicloud-agentarts.com`）就是该资源的数据面入口，插件在第一次建会话时自动取用并按资源名缓存，无需手工配置。也可用 `DSH_AGENTARTS_BROWSER_DATA_ENDPOINT` 覆盖（或沿用 SDK 的 `AGENTARTS_BROWSER_DATA_ENDPOINT` / `AGENTARTS_RUNTIME_DATA_ENDPOINT`）。

数据面凭据被拒时，错误信息会指明当前认证方式、该资源的 `api_key_name` 以及该改哪个环境变量，而不是只回一句 `Authentication failed!`。

## 4. 会话、并发与生命周期

- **一会话一浏览器**：以 DSH Agent 的 session id 为键；同一 DSH 进程里的多个会话互不干扰，同一会话内 cookie、标签页、历史连续。
- **懒启动 + 复用**：任何动作都会确保会话存在；`stop` 或闲置超过 `idleTtlMs`（默认 15 分钟）后释放，云端回收后安全的动作（`navigate`/`page`/`screenshot`/`tabs`/`new_tab`/`refresh`/`wait`）会自动重开会话重试一次；`click`/`type` 等不重试，而是提示先 `start`。
- **串行**：同一会话内的动作排队执行（点击不会与导航交错），两个工具都不声明 `isConcurrencySafe`。
- **空闲回收不误杀**：清扫在 per-key 锁内复查 `lastUsedAt`，清扫 A 的网络调用挂起期间刚被用过的 B 不会被停。
- **卸载即停**：插件卸载时停止所有会话并清理定时器；卸载后仍在途的调用直接失败（`was unloaded`），不会新建一个没有 sweeper 管的云沙盒。

## 5. 截图

- 默认 `format=jpeg`、`quality=80`、视口截图；`fullPage=true` 取整页。
- 服务返回 `{ result: { content: {"0": {type:"image", data, mime_type}}, is_error, structured_content } }`；插件也兼容把 Base64 放在其他常见字段（含 `data:` URI）的变体，并用魔数（PNG/JPEG/GIF/WebP）确认确实是图片，找到 https 链接时如实返回链接。
- 找到字节后：优先 `ctx.get('attachments').saveImage` 存成附件，模型收到真正的图片块（坐标即图片 CSS 像素）；没有附件服务、或当前模型路由不接受图片输入时，改写 `<cwd>/.agentarts-browser/screenshot-*.jpg` 并在结果里给出路径；超过 `maxScreenshotBytes`（默认 4 MiB）则提示降低 quality/分辨率。
- 动作失败不会伪装成成功：服务端用 `is_error: true` 标出失败动作，插件读取 `content` 里的原因并让工具调用失败。

## 6. 配置项

| 环境变量 | 默认 | 说明 |
| --- | --- | --- |
| `DSH_AGENTARTS_BROWSER_ENABLED` | `auto` | `auto` / `true` / `false` |
| `DSH_AGENTARTS_BROWSER_NAME` | — | 浏览器资源名（`auto` 下配置即启用） |
| `DSH_AGENTARTS_BROWSER_SESSION_NAME` | `dsh-<sessionId>` | 会话名（`[A-Za-z0-9_-]{1,128}`） |
| `DSH_AGENTARTS_BROWSER_AUTH_TYPE` | `API_KEY` | `API_KEY` / `IAM` |
| `DSH_AGENTARTS_BROWSER_API_KEY` | — | 数据面 key（`HUAWEICLOUD_SDK_BROWSER_API_KEY` 同样接受） |
| `DSH_AGENTARTS_BROWSER_DATA_ENDPOINT` | 自动发现 | 数据面入口覆盖 |
| `DSH_AGENTARTS_BROWSER_REGION` | `HUAWEICLOUD_SDK_REGION` → … | region |
| `DSH_AGENTARTS_BROWSER_SESSION_TIMEOUT` | `900` | 会话超时秒数 |
| `DSH_AGENTARTS_BROWSER_IDLE_TTL_MS` | `900000` | 闲置回收阈值 |
| `DSH_AGENTARTS_BROWSER_ALLOWED_DOMAINS` | — | 域名白名单（与黑名单互斥） |
| `DSH_AGENTARTS_BROWSER_BLOCKED_DOMAINS` | — | 域名黑名单 |
| `DSH_AGENTARTS_BROWSER_VERIFY_SSL` | `true` | `false` 或 CA bundle 路径 |
| `DSH_AGENTARTS_BROWSER_SCREENSHOT_DIR` | `<cwd>/.agentarts-browser` | 截图落盘目录 |
| `DSH_AGENTARTS_BROWSER_MAX_SCREENSHOT_BYTES` | `4194304` | 单张截图上限 |
| `DSH_AGENTARTS_BROWSER_MAX_TEXT_BYTES` | `16000` | 工具文本输出上限 |
| `DSH_AGENTARTS_BROWSER_DEBUG` | `false` | 调试日志 |
| `AGENTARTS_SDK_PATH` | — | 指向已构建的 `@huaweicloud/agentarts-sdk` 包目录 |

loader 行里的 `config`（bundle 的 `cordis.patch.yml` 或 profile patch）优先级低于环境变量，字段同名、驼峰：`enabled`、`browserName`、`authType`、`apiKey`、`dataEndpoint`、`region`、`sessionTimeout`、`idleTtlMs`、`allowedDomains`、`blockedDomains`、`verifySsl`、`screenshotDir`、`maxScreenshotBytes`、`maxTextBytes`、`sdkPath`、`debug`；另可用 `browserModule` 直接注入模块（测试用）。

## 7. SDK 依赖

包声明 `@huaweicloud/agentarts-sdk`；Adapter 的 profile 安装依赖时会一并装好。SDK 未安装或未构建时，工具调用报错会直接给出修复方式：把 `AGENTARTS_SDK_PATH` 指向 `agentarts-sdk-js` 里已构建的包目录（该目录必须含 `dist/`），或引用包名安装。

## 8. 验证

`test/browser.test.mjs` 共 35 项：工具注册与 schema、`enabled` 三态、懒启动/复用/按会话隔离、切资源、过期会话重试边界、截图（附件 / 文件 / 超限 / 只有链接 / 无法解析 / 纯文本模型）、页面与标签投影、状态输出不泄露 stream 端点、服务端 `is_error` 转工具失败、重定向落地 URL、只允许 http(s) URL、参数校验、凭据链与资源名缺失的提示（含无 env AK/SK、凭据链 `CredentialError` 透传）、控制面动作与 `confirm` 保护、SDK 缺失与真实 SDK 解析、配置优先级、闲置回收（含清扫与并发使用的竞态）、卸载回收与卸载后调用守卫。全部用假 SDK 跑，不联网。

真实链路（cn-southwest-2，资源 `browser-wj-01`，`API_KEY` 认证）实测：`admin list` 列出 13 个资源；`navigate https://example.com` → `page` → `screenshot` → `tabs` → `status` → `stop` 全部成功，端点由控制面自动发现，截图 1280×720 JPEG 落盘（本次环境未挂附件服务，走文件兜底）。工具真实输出片段：

```
Navigated to https://example.com. The page landed on https://example.com/.
Title: Example Domain
URL: https://example.com/
Screenshot saved to .../.agentarts-browser/screenshot-2026-12-03T09-26-41-239Z.jpg (no attachment service is mounted). Read it with the read_image tool to see the page.
1 open tab:
- 864F6B04411BCB92E3809ACB33981489 Example Domain — https://example.com/
Streams: automation_stream, live_view_stream
```

## 9. 已知限制

- 不把 automation / live-view 的 WebSocket 地址与签名头交给模型（可能携带凭据）；需要人工接管时用 `take_control` / `release_control`，再在 AgentArts 控制台看实时画面。
- `list_tabs` 的 `active` 字段当前恒为 `false`，判断当前页请用 `page`。
- 点击坐标是当前视口的 CSS 像素；页面滚动后需要重新 `screenshot` 或 `page` 确认位置。
- 一个 DSH 会话一个浏览器：并行研究多个站点时各自起自己的沙箱（受账号配额约束）。
- 服务端字段不在 SDK 契约内，投影是防御式的：识别不到结构化字段时回退为有界 JSON，不臆造字段。
