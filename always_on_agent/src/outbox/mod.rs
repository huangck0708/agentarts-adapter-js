//! 区分 Worker 事务入队、主动通知和出站消费三类操作。

pub mod notification;
pub mod notification_api;
pub mod reconciler;
pub mod recovery;
pub mod scheduler;
pub mod store;

pub use notification::{CheckedNotificationWriter, PgNotification, SendOutcome};
pub use reconciler::{ReconcileOutcome, RemoteLedger, RemoteReceipt, UnknownReconciler};
pub use recovery::OutboxRecoveryReport;
pub use scheduler::OutboxParams;
pub use store::{
    EnqueueOutcome, OutboundMessage, OutboxConsumerExt, OutboxError, OutboxSpecWriter, PgOutbox,
    UnknownResolution,
};

use crate::lakebase::Transaction;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    ImMessage { thread_id: String },
    ImCard { recipient: String, call_id: String },
    WebInject { session_id: String },
    WebInbox { user_id: String },
    Push { recipient: String },
}

#[derive(Debug, Clone)]
pub struct Message {
    pub agent_id: String,
    pub session_id: String,
    /// 同一条消息在重试时保持不变。
    pub message_id: String,
    pub target: Target,
    pub payload: Vec<u8>,
}

pub trait OutboxWriter {
    type Error;
    type Tx: Transaction;

    fn enqueue(
        &self,
        tx: &mut Self::Tx,
        message: Message,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// 主动通知的服务端写入接口。调用方先校验 Agent、会话和允许的投递目标。
pub trait NotificationWriter {
    type Error;

    fn send(&self, message: Message) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub struct Delivery {
    pub message: Message,
    pub seq: u64,
    pub lease_id: String,
}

pub trait OutboxConsumer {
    type Error;

    fn claim_next(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<Delivery>, Self::Error>> + Send;
    fn mark_delivered(
        &self,
        delivery: &Delivery,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn retry(
        &self,
        delivery: &Delivery,
        retry_at: SystemTime,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn mark_dead(
        &self,
        delivery: &Delivery,
        reason: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod integration_tests;
