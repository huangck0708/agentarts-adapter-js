//! 入站事件、来源防重、按 Agent 领取和租约校验。

pub mod approval;
pub mod content;
pub mod enqueue_api;
pub mod json;
pub mod lease;
pub mod recovery;
pub mod store;

pub use lease::InboxParams;
pub use recovery::{EventSummary, RecoveryReport};
pub use store::{InboxError, PgInbox, ScopedInboxWriter};

use crate::lakebase::Transaction;
use std::time::SystemTime;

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

pub struct Claim {
    pub agent_id: String,
    pub lease_id: String,
    pub events: Vec<Event>,
}

pub trait InboxConsumer {
    type Error;
    type Tx: Transaction;

    fn claim(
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
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod integration_tests;
