# @agentarts/dsh-skill-obs

把 AgentArts 平台声明的 OBS 技能接入 DSH。新版 `agent_metadata.skills_config` 使用**元数据目录 + 按需下载**：启动时不访问 OBS，模型首次加载某个技能时才下载该技能。旧版 `agent_metadata.skills` 保留原有的启动全量下载行为。

## 两种元数据格式

### `skills_config`（新版，懒加载）

```json
{
  "agent_metadata": {
    "skills_config": {
      "skill-id-1": { "name": "json-processor", "description": "格式化 JSON 数据", "version": "1.0.0" },
      "skill-id-2": { "name": "markdown-formatter", "description": "格式化 Markdown", "version": "2.0.0" }
    },
    "user_bucket": "my-skill-bucket"
  }
}
```

插件挂载时同步注册名为 `dsh-skill-obs` 的 DSH SkillProvider：

1. **启动**：仅解析并校验元数据，注册 provider；不创建挂载目录、不读取 SKILL.md、不访问 OBS，`apply` 不等待网络。
2. **首个模型请求前**：provider 的 `list()` 直接把 `name`、`description` 映射为 catalog 候选，因此模型能看到技能并决定是否调用。
3. **模型加载技能时**：provider 的 `get()` 才执行缓存检查、zip 下载、解压、frontmatter 修复和正文解析，并返回该技能的实际解压目录作为 `resourceBase`。
4. **缓存与发布**：默认只复用 `<AGENTRUN_DIR>/skills/<name>/` 中 SKILL.md 合法且 `.dsh-skill-obs.json` 的 `id/name/version` 完全匹配的目录；下载包先解压到同一文件系统的临时目录，全部校验通过后再发布，失败不会留下半成品。同一进程内对同一技能的并发 `get()` 共用一次下载，失败后的调用可以重试。
5. **取消**：调用方 abort 只结束自己的等待，不取消仍被其他调用方复用的共享下载；插件卸载会中止 provider 生命周期。

新版下 `cordis.patch.yml` 不再把 OBS 挂载目录注入 `skill-filesystem.customSkillDirs`，避免同一技能同时由两个 provider 提供。项目、用户目录中的其他技能仍由原有 `skill-filesystem` 加载。

### `skills`（旧版，兼容路径）

`"skillId:skillName:skillVer, ..."` 不含 description，无法在未下载时构造 DSH catalog。因此旧格式仍在 `apply` 中执行 `prepareAll` 并等待完成，再由 `skill-filesystem` 扫描静态注入的挂载目录。Headless 的 `loader.await()` 屏障与原有启动时序不变。

同时提供两种格式时，以 `skills_config` 为准；显式提供空的 `skills_config: {}` 表示没有 OBS 技能，不回退到旧 `skills`。

### 调用权限（可选）

平台可在每个技能项中提供 `invocation`，字段与 DSH 一致：

```json
{
  "name": "json-processor",
  "description": "格式化 JSON 数据",
  "version": "1.0.0",
  "invocation": { "modelInvocable": true, "userInvocable": false }
}
```

缺省时两者都为 `true`。平台 声明 决定下载前的 catalog 可见性；加载后，provider 将平台 声明 与包内 `disable-model-invocation` / `user-invocable` 取交集，任一来源禁止即禁止。若平台未提供 invocation，未下载包内的限制在首次 `get()` 前不可预知，因此该技能可能先出现在 catalog；DSH 的 `skill` 工具会在加载后再次检查定义，不向模型返回被禁用的技能正文。需要让受限技能从首次 catalog 起就隐藏时，平台必须下发对应 invocation。

## 刷新策略

| `forceRefresh` | 行为 | 适用 |
|---|---|---|
| **`false`（默认，含未设置）** | 新版要求目标目录 SKILL.md 合法且身份标记匹配；旧版要求名称与 frontmatter 合法。无效才重下 | SFS 共享挂载目录，跨会话/跨进程复用缓存 |
| `true` | 实际准备该技能时先删除目标目录，重新下载 | 每次使用都要重新拉取技能包 |

`AGENTRUN_SKILLS_FORCE_REFRESH=1` 开启强制刷新。新版的刷新发生在首次实际加载，而不是进程启动；旧版仍发生在每次启动。

## 配置来源

| 项 | 来源（优先级从高到低） |
|---|---|
| bundle `skillsConfig` / `agent_metadata.skills_config` / `AGENTRUN_SKILLS_CONFIG` | 新版技能映射；对象键为 skill id，每项必须含非空 `name`、`description`，`version`、`invocation` 可选 |
| bundle `skills` / `agent_metadata.skills` / `AGENTRUN_SKILLS` | 旧版 `"skillId:skillName:skillVer, ..."` |
| bundle `userBucket` / `agent_metadata.user_bucket` / `AGENTRUN_USER_BUCKET` | OBS 桶名；使用真实 OBS 下载时必填 |
| bundle `mountDir` / `AGENTRUN_DIR` | 默认技能目录为 `<AGENTRUN_DIR>/skills`，未设置时为 `/home/agentarts/skills` |
| bundle `region` / `HUAWEICLOUD_SDK_REGION` 等 | region，默认 `cn-southwest-2` |
| `HUAWEICLOUD_SDK_AK` / `HUAWEICLOUD_SDK_SK` | OBS 签名凭证，由 `createCredential()` 的凭证链解析 |
| `HUAWEICLOUD_SDK_SECURITY_TOKEN` | STS 临时 token（可选） |
| `OBS_ENDPOINT` | 真实 OBS 服务端点；未设时按 region 拼接，bucket 使用虚拟主机风格子域 |
| `AGENTRUN_SKILLS_OBS_ENDPOINT` | 测试用 `scheme://host` 覆盖，设置后跳过云签名 |

下载使用 `esdk-obs-nodejs` 的 `ObsClient.getObject({Bucket, Key, SaveAsFile})`。对象 key 保持现有规则：`agentarts/skills/<url-encoded skill_id>/<url-encoded name>.zip`。`version` 参与缓存身份校验，但**当前不参与对象 key**；平台若调整版本寻址规则，需要同步修改 `obsObjectKey()`。新版无身份标记的旧缓存会在首次使用时重下一次。

## zip 布局与校验

- 顶层 `<技能名>/SKILL.md` → 解压到挂载根下的该技能目录；
- 根目录直接 `SKILL.md` → 解压到 `挂载目录/<技能名>/`；
- 防 Zip Slip、限制解压总大小；所有文件写入临时目录，校验完成后发布并删除压缩包；
- `description` 含 `: ` 未加引号时自动修复；其他非法 frontmatter 会使该技能加载失败；
- 下载后的 frontmatter `name` 必须与平台声明一致，否则该次 `get()` 失败且不发布缓存；正文中的 description 和 invocation 以包内文件为准，并与平台 invocation 取交集。

## 失败与边界

- 旧版逐技能收集错误，单个失败不中断其他技能准备。
- 新版在对应 `get()` 时报告下载或解析错误，不影响其他技能的 catalog 和加载。
- 首次加载未缓存的大包会把网络延迟放到该次技能调用中。
- 进程内并发下载已单飞去重；多个进程同时首次准备同一技能时仍可能重复下载，但各自先写临时目录，只有完整且身份匹配的结果会发布为有效缓存。

## 本地验证

```bash
pnpm install
pnpm --filter @agentarts/dsh-skill-obs test
```

测试使用内存 zip 和可控 fetch/本地 HTTP server，无需真实 OBS。

## 与 Adapter 的关系

插件在 DSH 进程内运行，读取 DSH 子进程环境。Adapter 的 ACP 与官方 Headless 路径都会把 `skills`、`skills_config`、`user_bucket` 保留在子进程 `agent_metadata` 中；独立环境变量也可通过白名单注入。生产环境由 AgentArts 元数据服务或部署环境提供 OBS 凭证。
