//! 只有消费端和已持久化记录使用 Message。写入者只接受各自的业务输入。
use super::{Dependency, Kind, Message, Priority, Target};
use crate::{
    async_delivery::worker::invocations::ApprovalPolicy,
    delivery::{Route, valid_id},
    lakebase::Transaction,
};
use serde_json::json;

#[derive(Debug, Clone)]
pub struct OutputContext {
    pub agent_id: String,
    pub session_id: String,
    pub message_id: String,
    pub delivery_metadata: Route,
    pub trace_id: String,
}

#[derive(Debug, Clone)]
pub struct WorkerOutput {
    pub context: OutputContext,
    pub content: WorkerContent,
    pub priority: Priority,
    pub dependency: Dependency,
}

#[derive(Debug, Clone)]
pub enum WorkerContent {
    Final {
        text: String,
        artifact_ref: Option<String>,
    },
    Reminder {
        text: String,
    },
    Approval {
        text: String,
        call_id: String,
        callback_anchor_id: String,
        policy: ApprovalPolicy,
    },
}

/// Sender 没有指定卡片、外部路由类型或紧急优先级的字段。
#[derive(Debug, Clone)]
pub struct Notification {
    /// 由受信运行上下文提供，永远不从模型正文读取。
    pub source_key: String,
    /// 由宿主从当前 Claim 注入。每次重领更新，不参与已受理通知的业务指纹。
    pub lease_id: String,
    pub context: OutputContext,
    pub text: String,
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("invalid_output")]
    Invalid,
    #[error("message_id_conflict")]
    Conflict,
    #[error("outbox_unavailable")]
    Unavailable,
}

impl OutputContext {
    fn message(
        self,
        kind: Kind,
        body: serde_json::Value,
        priority: Priority,
        dependency: Dependency,
    ) -> Result<Message, WriteError> {
        let route = &self.delivery_metadata;
        if !route.valid()
            || !valid_id(&self.agent_id)
            || !valid_id(&self.session_id)
            || !valid_id(&self.message_id)
            || body["text"].as_str().is_none_or(|s| s.trim().is_empty())
            || matches!(&dependency,Dependency::After(id) if id==&self.message_id || !valid_id(id))
            || (kind == Kind::Final && priority == Priority::Urgent)
        {
            return Err(WriteError::Invalid);
        }
        let target = if kind == Kind::Approval {
            Target::ImCard {
                recipient: route.conversation_id.clone(),
                call_id: body["call_id"].as_str().ok_or(WriteError::Invalid)?.into(),
            }
        } else {
            Target::ImMessage {
                thread_id: route
                    .thread_id
                    .clone()
                    .unwrap_or_else(|| route.conversation_id.clone()),
            }
        };
        Ok(Message {
            agent_id: self.agent_id,
            session_id: self.session_id,
            message_id: self.message_id,
            target,
            payload: serde_json::to_vec(&body).map_err(|_| WriteError::Invalid)?,
            delivery_metadata: self.delivery_metadata,
            kind,
            priority,
            dependency,
            trace_id: self.trace_id,
        })
    }
}

impl TryFrom<WorkerOutput> for Message {
    type Error = WriteError;
    fn try_from(o: WorkerOutput) -> Result<Self, WriteError> {
        let (kind, payload) = match o.content {
            WorkerContent::Final { text, artifact_ref } => {
                let mut body = json!({"text":text});
                if let Some(reference) = artifact_ref {
                    body["artifact_ref"] = json!(reference)
                }
                (Kind::Final, body)
            }
            WorkerContent::Reminder { text } => (Kind::Reminder, json!({"text":text})),
            WorkerContent::Approval {
                text,
                call_id,
                callback_anchor_id,
                policy,
            } => {
                if !valid_id(&call_id) || !valid_id(&callback_anchor_id) || !policy.valid() {
                    return Err(WriteError::Invalid);
                }
                (
                    Kind::Approval,
                    json!({"text":text,"call_id":call_id,"callback_anchor_id":callback_anchor_id,
                    "policy_version":policy.policy_version,"authorized_approvers":policy.authorized_approvers,"expires_at":policy.expires_at}),
                )
            }
        };
        o.context.message(kind, payload, o.priority, o.dependency)
    }
}
impl TryFrom<Notification> for Message {
    type Error = WriteError;
    fn try_from(n: Notification) -> Result<Self, WriteError> {
        n.context.message(
            Kind::Notification,
            json!({"text":n.text}),
            Priority::Normal,
            Dependency::Unspecified,
        )
    }
}

pub trait OutboxWriter: crate::delivery::InstanceBound {
    type Tx: Transaction;
    /// 卡片的挂起记录和策略、出站消息、Inbox 完成由 Worker 依次写入（无数据库事务）。
    fn enqueue(
        &self,
        tx: &mut Self::Tx,
        output: WorkerOutput,
    ) -> impl Future<Output = Result<(), WriteError>> + Send;
}

/// ```compile_fail
/// use always_on_agent::async_delivery::outbox::{NotificationWriter,WorkerOutput};
/// async fn cannot_submit_worker_output(w:impl NotificationWriter, card:WorkerOutput) {
///     w.send(card).await.unwrap();
/// }
/// ```
pub trait NotificationWriter: crate::delivery::InstanceBound {
    fn send(
        &self,
        notification: Notification,
    ) -> impl Future<Output = Result<(), WriteError>> + Send;
}
