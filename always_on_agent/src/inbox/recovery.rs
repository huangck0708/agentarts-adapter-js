//! 运维入口（重放与列表）。
//!
//! 租约到期后由 claim 回收 processing 行（新令牌、attempts 递增），无独立
//! `recover_expired` 入口；Agent 级单活由「存在未过期 processing 行」检查保证。
//! replay 仅允许 failed → pending（保留 attempts 计数，人工运维动作），按平台事件实例
//! ID（identity event_id）定位；领取次数已耗尽（attempts >= max_attempts）时拒绝重放
//! 并保持 failed，避免事件回到 pending 后永远无法再被领取。list_events 供运维按
//! status/session 过滤查看。

use super::store::{InboxError, PgInbox};
use crate::lakebase::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use std::time::SystemTime;

// 无 tenant_id 列；replay 按 identity event_id 定位（无 seq）。
// 领取时 attempts 加一且仅领取 attempts < max_attempts 的事件，故重放必须校验剩余次数。
const REPLAY_EVENT: &str = "UPDATE inbox.inbox_events \
SET status='pending', lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, \
processed_at=NULL, updated_at=$2 \
WHERE agent_id=$1 AND event_id=$3 AND status='failed' AND attempts < max_attempts";

/// 重放未命中时区分原因。列序：0=status,1=attempts,2=max_attempts。
const SELECT_REPLAY_STATE: &str = "SELECT status, attempts, max_attempts \
FROM inbox.inbox_events WHERE agent_id=$1 AND event_id=$2";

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
    /// 运维重放：仅 failed 且仍有剩余领取次数的事件可回到 pending；保留 attempts 计数。
    /// 按 identity event_id 定位；次数耗尽返回 `BudgetExhausted`，其余未命中返回 `NotFound`。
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
            let state = tx
                .query(Statement::new(
                    "inbox.select_replay_state",
                    SELECT_REPLAY_STATE,
                    vec![Value::text(agent_id), Value::BigInt(event_id)],
                ))
                .await
                .map_err(InboxError::Storage)?;
            let _ = tx.rollback().await;
            let exhausted = state.first().is_some_and(|row| {
                row.text(0) == Some("failed")
                    && row
                        .int(1)
                        .zip(row.int(2))
                        .is_some_and(|(attempts, max)| attempts >= max)
            });
            return Err(if exhausted {
                InboxError::BudgetExhausted
            } else {
                InboxError::NotFound
            });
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
