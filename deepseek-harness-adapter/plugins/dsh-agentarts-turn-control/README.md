# DSH Managed Chat 轮次控制

用于 DSH `0.2.2-rc.3` ACP profile 的 Cordis 插件。Adapter 启动 DSH 子进程时自动加载
`cordis.patch.yml`，并在子进程专用的本机目录传递控制请求。

- `pause` 等当前 ReAct 步骤收尾，在下一步或轮次结束前停住。原 SSE 继续发送心跳。
- `resume` 放行被暂停的原轮次，后续事件继续写入原 SSE。
- `supplement` 结束原轮次并保存 Todo。同一会话的下一次 `completions` 提交补充内容时恢复 Todo。
- `cancel` 结束原轮次并清除 Todo。
- 通过 DSH 的用户问答服务将 Agent 反问和控制类工具确认交给 Managed Chat。
- 校验本轮选择的技能，并把 DSH 的模型用量和时延传给 Adapter。

补充输入的 Todo 保存在 `AGENTRUN_DIR/.agentarts-managed-chat/supplements`。
重启后接续时使用同一数据目录。公共 HTTP 和 SSE 由 Adapter 通过 SDK 管理。

`index.mjs` 是 DSH 直接加载的 ESM 入口，使用 Node 标准库和 Cordis 提供的服务。
构建阶段对 JavaScript 做语法检查，npm 包保留插件源码和相对路径。

在项目根目录先执行 `pnpm build`，再使用真实 DSH CLI 运行
`node scripts/smoke-acp.mjs /path/to/dsh/lib/bin.js`。
