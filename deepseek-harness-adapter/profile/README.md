# DSH profile 资产

- `package.json` 声明默认的 ACP bundle 和可选性能包的本地依赖。
- `cordis.patch.yml.tmpl` 由 Adapter 按模型、技能和启用的性能选项渲染。
- `cordis.yml` 是空根入口列表，由 DSH 维护。

默认准备 `$DSH_HOME/profiles/acp/`。`AGENT_RUNTIME_TYPE=DSH_HEADLESS` 与 `DSH_CLOUD_PERF` 一起使用时，准备 `$DSH_HOME/profiles/headless/`。Adapter 将所选插件的运行文件复制到对应 profile，模型和记忆密钥通过白名单环境传入子进程。
