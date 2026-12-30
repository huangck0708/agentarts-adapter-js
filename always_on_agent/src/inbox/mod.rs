//! 入站事件、来源防重、按 Agent 领取和租约校验。

pub mod approval;
pub mod content;
pub mod enqueue_api;
pub mod json;
pub mod lease;
pub mod recovery;
pub mod store;

pub use lease::InboxParams;
pub use recovery::EventSummary;
pub use store::{InboxError, PgInbox, ScopedInboxWriter};

use crate::lakebase::Transaction;
use std::time::SystemTime;

/// 任务类事件执行会话的保留命名空间前缀；完整 ID 为 `{TASK_SESSION_PREFIX}-{平台事件 ID}`。
///
/// 普通消息与审批答复的会话 ID 不得使用该命名空间（入队校验拒绝），避免网关分配的
/// 会话与 Worker 派生的任务会话重名、在执行端串用上下文。
pub const TASK_SESSION_PREFIX: &str = "task";

/// 会话 ID 是否落在任务保留命名空间（`task-` 前缀）。
pub fn is_task_session(session_id: &str) -> bool {
    session_id
        .strip_prefix(TASK_SESSION_PREFIX)
        .is_some_and(|rest| rest.starts_with('-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    UserMessage { session_id: String },
    Mention { session_id: String },
    ApprovalReply { session_id: String, call_id: String },
    Trigger,
    ScheduleFire,
    FollowUpFire,
}

impl EventKind {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::UserMessage { session_id }
            | Self::Mention { session_id }
            | Self::ApprovalReply { session_id, .. } => Some(session_id),
            Self::Trigger | Self::ScheduleFire | Self::FollowUpFire => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub agent_id: String,
    pub event_id: String,
    pub kind: EventKind,
    pub source_type: String,
    pub source_metadata: Vec<u8>,
    pub created_at: SystemTime,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Accepted,
    Duplicate,
}

pub trait InboxWriter {
    type Error;

    /// 成功返回时事件已持久化，重复请求返回已有记录对应的结果。
    fn enqueue(
        &self,
        event: Event,
    ) -> impl Future<Output = Result<EnqueueResult, Self::Error>> + Send;
}

/// 一条已领取事件及其 Inbox 行号。
#[derive(Debug, Clone)]
pub struct ClaimedEvent {
    /// `inbox.inbox_events.id`，Inbox 行号；仅本库内有效。
    pub id: i64,
    /// 事件本体；`event.event_id` 仍是来源侧事件 ID。
    pub event: Event,
}

pub struct Claim {
    pub agent_id: String,
    pub lease_id: String,
    pub events: Vec<ClaimedEvent>,
}

/// 结算提交结果未知时，本次领取在库中的归属状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    /// 事件仍为 `processing` 且租约仍归本次领取，可以安全重试结算。
    Owned,
    /// 事件已是 `done`，提交已生效，无需再次结算。
    Completed,
    /// 事件已不属于本次领取（租约被取代或状态被改写），不得再写。
    Lost,
}

pub trait InboxConsumer {
    type Error;
    type Tx: Transaction;

    /// 按合并规则领取一批待处理事件。
    fn claim(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<Claim>, Self::Error>> + Send;
    /// 领取恰好一条待处理事件，不做合并。
    ///
    /// 领取提交结果未知时按事件 ID 与租约令牌回查：已落库则恢复登记并返回本次
    /// Claim；确认未落库才返回 `None` 供下一轮重新领取。
    fn claim_one(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<Claim>, Self::Error>> + Send;
    fn renew(&self, claim: &Claim) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// 校验租约仍有效，并在调用者的事务中完成对应事件。
    fn complete(
        &self,
        tx: &mut Self::Tx,
        claim: &Claim,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn fail(
        &self,
        claim: &Claim,
        reason: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// 按事件 ID 与租约令牌核对库中状态，用于结算提交结果未知时决定后续动作。
    fn settlement(
        &self,
        claim: &Claim,
    ) -> impl Future<Output = Result<Settlement, Self::Error>> + Send;
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod integration_tests;
