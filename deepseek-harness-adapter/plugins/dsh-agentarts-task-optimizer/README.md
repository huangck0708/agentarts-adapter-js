# AgentArts 任务优化

包名 `@agentarts/dsh-agentarts-task-optimizer`，适用于 DSH `0.2.2-rc.3`。

插件在 Agent 创建时检查模型路由的 `inputModalities`。模型未声明图像输入时，限制该 Agent 的 `read_image` 等图像工具。能力筛选与 Adapter 的 `allowed_tools` 白名单叠加。

## 在同一会话中切换模型

插件监听 `model/selection` 事件。切换模型路由时，它先解除自己施加的旧限制，再查询新模型的图像输入能力，无需重建 Agent。

- 从纯文本模型切到支持图像输入的模型后，`read_image` 可按现有工具白名单恢复可用。
- 从支持图像输入的模型切回纯文本模型后，能力查询完成时会重新隐藏 `read_image`。

能力查询是异步的。快速连续切换时，插件会忽略上一条路由晚到的查询结果。查询失败时，工具可见性由现有工具策略决定。

## 启用

设置 `DSH_CLOUD_PERF=tools`，重新执行 `agentarts-adapter prepare-profile` 后启动。自定义多模态模型在 `model_config.input_modalities` 中声明 `["text", "image"]`，Adapter 会传给 DSH 的模型路由。

## 配置

配置行 ID 为 `dsh-agentarts-task-optimizer`。

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `hideUnsupportedMediaTools` | `true` | 按模型的图像输入能力筛选工具 |
| `mediaToolNames` | `[read_image]` | 需要图像输入支持的全局工具名 |
| `enableBatchingGuidance` | `false` | 添加一段静态提示，鼓励批量检查和复用中间结果 |
| `guidanceOrder` | `850` | 批处理提示在系统提示中的排序位置 |
