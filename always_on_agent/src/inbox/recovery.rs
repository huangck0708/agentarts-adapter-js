//! 运维入口（重放与列表）。
//!
//! B9/C1：本期不做租约过期回收——`recover_expired` 已删除。Agent 级单活由 claim 的
//! 「存在 processing 行」检查保证；崩溃恢复本期不做（用户已确认 at-most-once 降级）。
//! replay 仅允许 failed → pending（保留 attempts 计数，人工运维动作），按平台事件实例
//! ID（identity event_id）定位。list_events 供运维按 status/session 过滤查看。

use super::store::{InboxError, PgInbox};
use crate::lakebase::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use std::time::SystemTime;

// 无 tenant_id 列；replay 按 identity event_id 定位（无 seq）。
const REPLAY_EVENT: &str = "UPDATE inbox.inbox_events \
SET status='pending', lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, \
processed_at=NULL, updated_at=$2 \
WHERE agent_id=$1 AND event_id=$3 AND status='failed'";

const LIST_EVENTS: &str = "SELECT event_id, extra_metadata->>'source_event_id', event_type, \
session_id, status, attempts, created_at \
FROM inbox.inbox_events WHERE agent_id=$1 \
AND ($2::text IS NULL OR status=$2) AND ($3::text IS NULL OR session_id=$3) \
ORDER BY event_id LIMIT $4";

/// 事件摘要（用于运维列表）。`event_id` 为平台事件实例 ID（identity 主键）；
/// `source_event_id` 为来源侧 ID（extra_metadata.source_event_id）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSummary {
    pub event_id: i64,
    pub source_event_id: String,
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
    /// 运维重放：仅 failed 事件可回到 pending；保留 attempts 计数。按 identity event_id 定位。
    pub async fn replay(&self, agent_id: &str, event_id: i64) -> Result<(), InboxError<Db::Error>> {
        let now = self.clock_now();
        let mut tx = self.db().begin().await.map_err(InboxError::Storage)?;
        let affected = tx
            .execute(Statement::new(
                "inbox.replay_event",
                REPLAY_EVENT,
                vec![
                    Value::text(agent_id),
                    Value::timestamp(now),
                    Value::BigInt(event_id),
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
        event_id: row.int(0).ok_or_else(corrupt)?,
        source_event_id: row.text(1).ok_or_else(corrupt)?.to_owned(),
        event_type: row.text(2).ok_or_else(corrupt)?.to_owned(),
        session_id: row.text(3).map(str::to_owned),
        status: row.text(4).ok_or_else(corrupt)?.to_owned(),
        attempt: row.int(5).ok_or_else(corrupt)?,
        created_at: row.timestamp(6).ok_or_else(corrupt)?,
    })
}
