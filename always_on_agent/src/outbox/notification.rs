//! 主动通知写入（冻结 [`NotificationWriter`] 的受控实现）。
//!
//! 服务端入队前做四项校验：
//! - Agent 绑定：消息 agent_id 必须等于本实例绑定的 Agent；
//! - 会话归属：(agent, session) 存在于 inbox_events（兼容假设：session_catalog 已折叠移除，
//!   session_log 只暴露 SessionReader.snapshot 缝、无会话生命周期状态查询，故「未关闭」
//!   检测无数据源，待补状态缝）；
//! - 目标白名单：仅 ImMessage（纯文本通知）；`thread_id` 为空表示会话本身（投递契约
//!   允许线程缺失，不得用执行会话 ID 替代）；审批卡只走 Worker 事务；
//! - 限流：窗口内条数落库统计（默认 60s 内 10 条；超限返回 RateLimited，不入队不重试）。
//!
//! 限流与入队在同一事务内完成：先对 Agent 取事务级 advisory lock，再统计窗口内已有通知，
//! 未超限才写 outbox。这样多个副本共享同一份计数，进程崩溃或重启也不会把预算清零
//! （早期实现用进程内滑动窗口，多副本可被绕过，且重启即重置）。

use super::store::{EnqueueOutcome, OutboundMessage, OutboxError, OutboxSpecWriter, PgOutbox};
use super::{Message, NotificationWriter, Target};
use crate::inbox::json::Json;
use crate::lakebase::{
    Clock, LakeBase, SqlTransaction, Statement, SystemClock, Transaction, Value,
};
use std::sync::Arc;
use std::time::SystemTime;

/// send_checked 的结果：新入队或幂等重复。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Accepted { seq: i64 },
    Duplicate,
}

/// 带结果的通知写入缝（HTTP 层需区分 accepted/duplicate）。
pub trait CheckedNotificationWriter {
    type Error;

    fn send_checked(
        &self,
        message: Message,
    ) -> impl Future<Output = Result<SendOutcome, Self::Error>> + Send;
}

// 兼容假设：会话归属由 (agent, session) 在 inbox_events 的存在性表示。session_catalog
// 已移除、session_log 无状态查询缝，故暂缺关闭检测。
const SESSION_EXISTS: &str =
    "SELECT 1 FROM inbox.inbox_events WHERE agent_id=$1 AND session_id=$2 LIMIT 1";

/// 事务级 advisory lock：同一 Agent 的限流统计与入队串行，跨副本共享。
const LOCK_AGENT: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

/// 窗口内已入队通知数（按 correlation.kind 过滤，不含审批卡等其它投递）。
const COUNT_RECENT: &str = "SELECT count(*)::bigint FROM outbox.outbox_messages \
WHERE agent_id=$1 AND correlation->>'kind'='notification' AND created_at > $2";

/// 主动通知服务：绑定单个 Agent 与租户库。
pub struct PgNotification<Db> {
    outbox: PgOutbox<Db>,
    agent_id: String,
    clock: Arc<dyn Clock>,
}

impl<Db> PgNotification<Db> {
    pub fn new(outbox: PgOutbox<Db>, agent_id: impl Into<String>) -> Self {
        Self {
            outbox,
            agent_id: agent_id.into(),
            clock: Arc::new(SystemClock),
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }
}

impl<Db> CheckedNotificationWriter for PgNotification<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;

    async fn send_checked(&self, message: Message) -> Result<SendOutcome, Self::Error> {
        if message.agent_id != self.agent_id {
            return Err(OutboxError::Forbidden("agent binding mismatch"));
        }
        if !matches!(message.target, Target::ImMessage { .. }) {
            return Err(OutboxError::Forbidden("notification target not allowed"));
        }
        if message.message_id.is_empty() || message.session_id.is_empty() {
            return Err(OutboxError::InvalidMessage("empty session_id/message_id"));
        }

        let payload = Json::parse(&message.payload)
            .map_err(|_| OutboxError::InvalidMessage("payload must be JSON"))?;
        if payload.as_object().is_none() {
            return Err(OutboxError::InvalidMessage("payload must be object"));
        }
        let metadata = match payload.get("delivery_metadata") {
            Some(value) if value.as_object().is_some() => value.clone(),
            Some(_) => {
                return Err(OutboxError::InvalidMessage(
                    "delivery_metadata must be object",
                ));
            }
            None => {
                let mut map = std::collections::BTreeMap::new();
                map.insert("provider".to_owned(), Json::String("colink".into()));
                Json::Object(map)
            }
        };

        let now = self.clock.now();
        let params = self.outbox.params();
        let since = now
            .checked_sub(params.notification_window)
            .unwrap_or(SystemTime::UNIX_EPOCH);

        // 单事务：会话存在性 → Agent 级抢锁 → 窗口计数 → 未超限才入队。
        let mut tx = self
            .outbox
            .db()
            .begin()
            .await
            .map_err(OutboxError::Storage)?;
        let sessions = tx
            .query(Statement::new(
                "notification.session_exists",
                SESSION_EXISTS,
                vec![
                    Value::text(&self.agent_id),
                    Value::text(&message.session_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if sessions.is_empty() {
            let _ = tx.rollback().await;
            return Err(OutboxError::Forbidden("session not owned by agent"));
        }
        tx.query(Statement::new(
            "notification.lock_agent",
            LOCK_AGENT,
            vec![Value::text(&self.agent_id)],
        ))
        .await
        .map_err(OutboxError::Storage)?;
        let counted = tx
            .query(Statement::new(
                "notification.count_recent",
                COUNT_RECENT,
                vec![Value::text(&self.agent_id), Value::timestamp(since)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let recent = counted.first().and_then(|row| row.int(0)).unwrap_or(0);
        if recent >= i64::from(params.notification_limit) {
            let _ = tx.rollback().await;
            return Err(OutboxError::RateLimited);
        }

        let spec = OutboundMessage {
            message,
            kind: "notification".to_owned(),
            delivery_metadata: metadata.canonical(),
        };
        let outcome = self.outbox.enqueue_spec(&mut tx, spec).await?;
        tx.commit().await.map_err(|_| OutboxError::CommitUnknown)?;
        Ok(match outcome {
            EnqueueOutcome::Accepted { seq } => SendOutcome::Accepted { seq },
            EnqueueOutcome::Duplicate => SendOutcome::Duplicate,
        })
    }
}

impl<Db> NotificationWriter for PgNotification<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;

    async fn send(&self, message: Message) -> Result<(), Self::Error> {
        self.send_checked(message).await.map(|_| ())
    }
}
