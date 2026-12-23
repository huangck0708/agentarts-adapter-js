//! 过期回收与运维入口。
//!
//! 回收仅由数据库中的租约时间戳判定，不依赖进程内状态：过期 processing 事件
//! attempts+1 后回到 pending（未超限）或转 failed（超限；attempts 已达上限不再自增，
//! 以满足 attempts<=max_attempts CHECK）。原 worker_leases 表已折叠移除；Agent 级
//! 单活现由 claim 应用层检查保证，故回收不再清除 worker 租约（leases_cleared 恒为 0，
//! 字段保留以兼容运维报告）。全部在一个短事务内完成。replay 仅允许 failed → pending
//! （保留 attempts 计数，人工运维动作）。

use super::store::{InboxError, PgInbox};
use crate::lakebase::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use std::time::SystemTime;

// 无 tenant_id 列；attempts<=max_attempts，故 failed 分支不自增。
const RECOVER_TO_FAILED: &str = "UPDATE inbox.inbox_events \
SET status='failed', last_error='max_attempts_exceeded', \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, processed_at=$1, updated_at=$1 \
WHERE status='processing' AND lease_expires_at <= $1 AND attempts >= $2";

const RECOVER_TO_PENDING: &str = "UPDATE inbox.inbox_events \
SET status='pending', attempts=attempts+1, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, available_at=$1, updated_at=$1 \
WHERE status='processing' AND lease_expires_at <= $1 AND attempts < $2";

const REPLAY_EVENT: &str = "UPDATE inbox.inbox_events \
SET status='pending', lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, \
processed_at=NULL, updated_at=$2 \
WHERE agent_id=$1 AND seq=$3 AND status='failed'";

const LIST_EVENTS: &str = "SELECT seq, extra_metadata->>'source_event_id', event_type, \
session_id, status, attempts, created_at \
FROM inbox.inbox_events WHERE agent_id=$1 \
AND ($2::text IS NULL OR status=$2) AND ($3::text IS NULL OR session_id=$3) \
ORDER BY seq LIMIT $4";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub requeued: u64,
    pub failed: u64,
    /// 原 worker_leases 清除计数；该表已折叠进应用层单活，恒为 0（保留兼容字段）。
    pub leases_cleared: u64,
}

/// 事件摘要（用于运维列表）。`event_id` 为来源侧 ID（extra_metadata.source_event_id）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSummary {
    pub seq: i64,
    pub event_id: String,
    pub event_type: String,
    pub session_id: Option<String>,
    pub status: String,
    pub attempt: i64,
    pub created_at: SystemTime,
}

impl<Db> PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    /// 在单个事务内回收本租户库所有过期 processing 事件。
    pub async fn recover_expired(&self) -> Result<RecoveryReport, InboxError<Db::Error>> {
        let now = self.clock_now();
        let max_attempts = i32::try_from(self.params().max_attempts).unwrap_or(i32::MAX);
        let mut tx = self.db().begin().await.map_err(InboxError::Storage)?;
        // 先转 failed 再回 pending，避免同一行被两条语句先后命中。
        let failed = tx
            .execute(Statement::new(
                "inbox.recover_expired_failed",
                RECOVER_TO_FAILED,
                vec![Value::timestamp(now), Value::Int(max_attempts)],
            ))
            .await
            .map_err(InboxError::Storage)?;
        let requeued = tx
            .execute(Statement::new(
                "inbox.recover_expired_pending",
                RECOVER_TO_PENDING,
                vec![Value::timestamp(now), Value::Int(max_attempts)],
            ))
            .await
            .map_err(InboxError::Storage)?;
        tx.commit().await.map_err(|_| InboxError::CommitUnknown)?;
        Ok(RecoveryReport {
            requeued,
            failed,
            leases_cleared: 0,
        })
    }

    /// 运维重放：仅 failed 事件可回到 pending；保留 attempts 计数。
    pub async fn replay(&self, agent_id: &str, seq: i64) -> Result<(), InboxError<Db::Error>> {
        let now = self.clock_now();
        let mut tx = self.db().begin().await.map_err(InboxError::Storage)?;
        let affected = tx
            .execute(Statement::new(
                "inbox.replay_event",
                REPLAY_EVENT,
                vec![
                    Value::text(agent_id),
                    Value::timestamp(now),
                    Value::BigInt(seq),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(InboxError::NotFound);
        }
        tx.commit().await.map_err(|_| InboxError::CommitUnknown)
    }

    /// 运维列表：按 status/session 过滤（None 表示不过滤）。
    pub async fn list_events(
        &self,
        agent_id: &str,
        status: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EventSummary>, InboxError<Db::Error>> {
        let rows = {
            let mut tx = self.db().begin().await.map_err(InboxError::Storage)?;
            let rows = tx
                .query(Statement::new(
                    "inbox.list_events",
                    LIST_EVENTS,
                    vec![
                        Value::text(agent_id),
                        status.map(Value::text).unwrap_or(Value::Null),
                        session_id.map(Value::text).unwrap_or(Value::Null),
                        Value::Int(limit.min(i32::MAX as usize) as i32),
                    ],
                ))
                .await
                .map_err(InboxError::Storage)?;
            tx.commit().await.map_err(|_| InboxError::CommitUnknown)?;
            rows
        };
        rows.iter().map(summary_from_row).collect()
    }
}

fn summary_from_row<E>(row: &Row) -> Result<EventSummary, InboxError<E>> {
    let corrupt = || InboxError::InvalidEvent("corrupt inbox row");
    Ok(EventSummary {
        seq: row.int(0).ok_or_else(corrupt)?,
        event_id: row.text(1).ok_or_else(corrupt)?.to_owned(),
        event_type: row.text(2).ok_or_else(corrupt)?.to_owned(),
        session_id: row.text(3).map(str::to_owned),
        status: row.text(4).ok_or_else(corrupt)?.to_owned(),
        attempt: row.int(5).ok_or_else(corrupt)?,
        created_at: row.timestamp(6).ok_or_else(corrupt)?,
    })
}
