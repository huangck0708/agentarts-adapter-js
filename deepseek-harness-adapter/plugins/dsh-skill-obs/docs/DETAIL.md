# dsh-skill-obs — OBS skill provider

## 用途

将 AgentArts 平台声明的 OBS 技能接入 DSH。新版 `skills_config` 在启动时提供 catalog，在模型实际加载技能时下载；旧版 `skills` 保持启动全量下载。

## 时序

### 新版 `agent_metadata.skills_config`

- `apply` 同步注册 `dsh-skill-obs` SkillProvider，不访问 OBS、不等待下载；
- `list()` 使用平台下发的 `name`、`description` 生成候选，首个模型请求即可看到完整技能目录；
- `get()` 按需检查 SFS 缓存及 `id/name/version` 身份标记，未命中时下载到临时目录，完成解压和 frontmatter 校验后再发布，返回正文和实际资源目录；
- 同一进程内的并发加载共享下载任务，单个调用方取消不影响其他调用方；竞争发布时保留完整且身份匹配的目录；

### 旧版 `agent_metadata.skills`

- `apply` 中等待 `prepareAll` 全量下载和解压；
- `skill-filesystem.customSkillDirs` 指向同一挂载目录；
- Headless 在创建 Agent 前等待 `loader.await()`，因此首次 catalog 组装能看到已下载技能。

## 输入

- `agent_metadata.skills_config`：`{ "skill_id": { "name": "...", "description": "...", "version": "...", "invocation": { "modelInvocable": true, "userInvocable": true } } }`，后两者可选；
- `agent_metadata.skills`（旧版）：`skillId:skillName:skillVer` 逗号分隔列表；
- `agent_metadata.user_bucket`：OBS 桶名；
- `AGENTRUN_DIR`：基目录，技能位于 `<AGENTRUN_DIR>/skills`（默认 `/home/agentarts/skills`）；
- `HUAWEICLOUD_SDK_AK` / `HUAWEICLOUD_SDK_SK` / `HUAWEICLOUD_SDK_SECURITY_TOKEN`：OBS 签名凭证。

新版优先于旧版。OBS 对象 key 仍为 `agentarts/skills/<skill_id>/<name>.zip`，`version` 参与缓存校验但不参与寻址。平台 invocation 决定下载前的 catalog 可见性；加载后与包内限制取交集。未提供平台 invocation 时，包内限制只能在首次加载后获知。

## 输出

- 新版 provider：`list()` 返回平台元数据候选；`get()` 返回 DSH `SkillDefinition`，包含 `content` 和解压目录 `resourceBase`。
- 旧版 `prepareAll`：`{ mountDir, dirs, items: [{ id, name, ok, dir, fixed, error }], warnings }`。
