# LakeBase 迁移执行约定

本目录存放 LakeBase（PostgreSQL 方言）的迁移脚本，供常驻智能体 Inbox/Outbox 存储层使用。

## 执行器（已实现：`super::migrate`）

统一迁移执行器位于 `src/lakebase/migrate.rs`（`Migrator`），落实以下约定：

- **版本序**：脚本按文件名时间戳前缀（`YYYYMMDDHHMMSS_`）升序执行；内嵌清单
  `embedded_migrations()` 经 `include_str!` 把脚本编进二进制，运行期不依赖文件系统。
- **校验和不可变**：每个版本的 FNV-1a 校验和记录在 `public.schema_migrations`；
  已执行版本的内容若与内嵌脚本不一致即报 `ChecksumMismatch` 并停止——**迁移文件一经执行
  不可修改，修正须新增文件**。本期建表脚本尚未在任何持久库执行，故按架构师基线原地重写。
- **一文件一事务 / 单语句拆分**：PG 直连通道下一文件一事务；Data API 通道无多语句事务，
  执行器按 `split_statements`（尊重单引号/美元引用/行注释）拆成单条幂等语句逐条执行，
  建表/建 schema 用 `IF NOT EXISTS` 保证可重入。
- **启动锁**：执行前取 `pg_advisory_lock`（固定键）串行化并发启动，结束后释放。
  注意 advisory lock 是会话级锁，Data API 每次 `execute_sql` 可能落在不同后端会话，
  故该通道下启动锁退化为尽力而为（待决，owner 王军/架构师）；PG 直连通道语义完整。
- **失败即停**：任一语句失败立即返回错误，不记录该版本，后续版本不再执行。

## 当前脚本（架构师 `lakebase_inbox_outbox.sql` 严格基线）

| 文件 | 作用 |
| --- | --- |
| `20261218091000_inbox_create_events.sql` | `inbox.inbox_events`：`event_id` IDENTITY 主键、`correlation` jsonb 承载 event_id/source_type、无 seq/唯一键/索引 |
| `20261218092000_outbox_create_messages.sql` | `outbox.outbox_messages`：`outbox_id` IDENTITY 主键、`correlation` jsonb 承载 message_id/kind/receipt_ref、无 stable_id/tenant_id/唯一键/索引 |
| `20261218092500_ledger_create.sql` | `outbox.ledger`：`ledger_id` uuid 主键、`outbox_id` bigint 关联消息（架构师原 uuid 矛盾已按 bigint 修正并反馈）、`stable_id` 保留唯一去重 |

> 迁移脚本由王军负责提交入库；执行器与脚本内容在本期按已确认决策原地重写，
> 尚未在持久/测试库执行。身份主键替代 seq、幂等/单活降级为应用层 SELECT-then-INSERT
> 与条件 UPDATE 围栏、租约删除过期语义等决策详见详细设计与 `column_types.rs` 注册表。