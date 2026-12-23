//! 主动通知写入（冻结 [`NotificationWriter`] 的受控实现）。
//!
//! 服务端入队前做三项校验：
//! - Agent 绑定：消息 agent_id 必须等于本实例绑定的 Agent；
//! - 会话归属：(agent, session) 存在于 inbox_events（兼容假设：session_catalog 已折叠移除，
//!   session_log 只暴露 SessionReader.snapshot 缝、无会话生命周期状态查询，故「未关闭」
//!   检测无数据源，待补状态缝）；
//! - 目标白名单：仅 ImMessage（纯文本通知）；审批卡只走 Worker 事务。
//!
//! 校验通过后经 [`OutboxSpecWriter`] 以 kind=notification 入队；限流用滑动窗口令牌桶
//! （默认 60s 内 10 条；超限返回 RateLimited，不入队不重试）。

use super::store::{EnqueueOutcome, OutboundMessage, OutboxError, OutboxSpecWriter, PgOutbox};
use super::{Message, NotificationWriter, Target};
use crate::inbox::json::Json;
use crate::lakebase::{
    Clock, LakeBase, SqlTransaction, Statement, SystemClock, Transaction, Value,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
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

/// 滑动窗口限流：窗口内发送时间戳队列。
struct SlidingWindow {
    sent_at: VecDeque<SystemTime>,
}

impl SlidingWindow {
    fn new() -> Self {
        Self {
            sent_at: VecDeque::new(),
        }
    }

    /// 尝试取一个令牌；窗口满时返回 false。
    fn try_acquire(&mut self, now: SystemTime, limit: u32, window: std::time::Duration) -> bool {
        while let Some(front) = self.sent_at.front() {
            match now.duration_since(*front) {
                Ok(elapsed) if elapsed >= window => {
                    self.sent_at.pop_front();
                }
                _ => break,
            }
        }
        if self.sent_at.len() >= limit as usize {
            return false;
        }
        self.sent_at.push_back(now);
        true
    }
}

/// 主动通知服务：绑定单个 Agent 与租户库。
pub struct PgNotification<Db> {
    outbox: PgOutbox<Db>,
    agent_id: String,
    clock: Arc<dyn Clock>,
    window: Mutex<SlidingWindow>,
}

impl<Db> PgNotification<Db> {
    pub fn new(outbox: PgOutbox<Db>, agent_id: impl Into<String>) -> Self {
        Self {
            outbox,
            agent_id: agent_id.into(),
            clock: Arc::new(SystemClock),
            window: Mutex::new(SlidingWindow::new()),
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

impl<Db> PgNotification<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    async fn validate_session(&self, session_id: &str) -> Result<(), OutboxError<Db::Error>> {
        let mut tx = self
            .outbox
            .db()
            .begin()
            .await
            .map_err(OutboxError::Storage)?;
        let rows = tx
            .query(Statement::new(
                "notification.session_exists",
                SESSION_EXISTS,
                vec![Value::text(&self.agent_id), Value::text(session_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        tx.commit().await.map_err(|_| OutboxError::CommitUnknown)?;
        if rows.is_empty() {
            return Err(OutboxError::Forbidden("session not owned by agent"));
        }
        // 存在性通过：关闭状态无数据源（session_log 状态缝缺口，待确认）。
        Ok(())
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
        self.validate_session(&message.session_id).await?;

        let now = self.clock.now();
        let params = self.outbox.params();
        let acquired = self
            .window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_acquire(now, params.notification_limit, params.notification_window);
        if !acquired {
            return Err(OutboxError::RateLimited);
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
        let spec = OutboundMessage {
            message,
            kind: "notification".to_owned(),
            delivery_metadata: metadata.canonical(),
        };
        let mut tx = self
            .outbox
            .db()
            .begin()
            .await
            .map_err(OutboxError::Storage)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn sliding_window_limits_and_expires() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let window = Duration::from_secs(60);
        let mut limiter = SlidingWindow::new();
        for index in 0..10 {
            assert!(limiter.try_acquire(base + Duration::from_secs(index), 10, window));
        }
        assert!(!limiter.try_acquire(base + Duration::from_secs(30), 10, window));
        // 第 0 秒的令牌在 60s 后滑出窗口。
        assert!(limiter.try_acquire(base + Duration::from_secs(60), 10, window));
        // 同一时刻窗口仍满（令牌 1..9 与 60）；到 61s 第 1 秒令牌滑出，重新放行。
        assert!(!limiter.try_acquire(base + Duration::from_secs(60), 10, window));
        assert!(limiter.try_acquire(base + Duration::from_secs(61), 10, window));
    }
}
