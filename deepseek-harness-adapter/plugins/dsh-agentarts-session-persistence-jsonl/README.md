# AgentArts JSONL 会话持久化

包名 `@agentarts/dsh-agentarts-session-persistence-jsonl`，适用于 DSH `0.2.2-rc.3`。

bundle 替换 DSH 的默认 `session-persistence-jsonl`。在 Linux 新建普通会话时，它复用已同步的公共目录状态，合并并发建会话的父目录 `fsync`，并在持有写租约期间复用追加文件句柄。恢复已有会话、带历史的 fork 和 Windows 上的会话创建使用原生后端。

## 启用

设置 `DSH_CLOUD_PERF=persistence`，重新执行 `agentarts-adapter prepare-profile` 后启动。Adapter 使用现有的 `${AGENTRUN_DIR}/sessions` 和 Zstd 编码。回滚时移除 `persistence` 并重新准备 profile，使用原来的目录和压缩格式。

## 配置

配置行 ID 为 `dsh-agentarts-session-persistence-jsonl`。

| 字段 | 默认值 | 用途 |
| --- | --- | --- |
| `root` | bundle 使用 `dshHomePath('sessions')` | 会话存储根目录，Adapter 会覆盖这个值 |
| `compression` | `zstd` | `zstd` 写 `session.v4.jsonl.zstd`，`none` 写未压缩的 JSONL |
| `listConcurrency` | `3` | 列举会话时读取目录和头部的并发数 |
| `cacheSyncedParentDirs` | `true` | 进程内缓存已同步的公共目录状态 |
| `reuseAppendFd` | `true` | 写租约期间复用追加文件句柄 |
