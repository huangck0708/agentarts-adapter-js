# DSH profile 资产

- `package.json` 声明默认的 ACP bundle 和可选性能包的本地依赖。
- `cordis.patch.yml.tmpl` 由 Adapter 按模型、技能和启用的性能选项渲染。
- `cordis.yml` 是空根入口列表，由 DSH 维护。

`agentarts-adapter prepare-profile` 生成 `$DSH_HOME/profiles/acp/`，并复制所选插件的运行文件。通过 `DSH_CLOUD_PERF` 启用可选性能插件。模型和记忆密钥通过白名单环境传入 ACP 子进程。
