//! 本地结算替身。只在 commit 时用一次条件写发布挂起策略、输出和完成状态。
use super::{Queues, State};
use crate::{
    async_delivery::inbox::{Claim, EventKind, ExecutionFailure, InboxConsumer},
    async_delivery::outbox::{Message, OutboxWriter, WorkerOutput, WriteError},
    bucket::{StoreError, change},
    lakebase::{LakeBase, Transaction},
};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

#[derive(Serialize, Deserialize)]
pub(super) struct Active {
    lease_id: String,
    key: String,
    until: SystemTime,
}

pub use crate::async_delivery::worker::SettlementError;
impl crate::async_delivery::worker::SettlementWrites for Queues {}
pub struct MockTx {
    queue: Queues,
    outputs: Vec<Message>,
    completion: Option<Claim>,
    failed: bool,
}

impl LakeBase for Queues {
    type Tx = MockTx;
    type Error = SettlementError;
    async fn begin(&self) -> Result<Self::Tx, SettlementError> {
        Ok(MockTx {
            queue: self.clone(),
            outputs: Vec::new(),
            completion: None,
            failed: false,
        })
    }
}
impl Transaction for MockTx {
    type Error = SettlementError;
    async fn rollback(self) -> Result<(), SettlementError> {
        Ok(())
    }
    async fn commit(self) -> Result<(), SettlementError> {
        if self.failed {
            return Err(SettlementError::Invalid);
        }
        let claim = self.completion.ok_or(SettlementError::Invalid)?;
        change(
            &self.queue.bucket,
            &self.queue.id,
            |current: Option<State>| {
                let mut s = current.ok_or(StoreError)?;
                s.check_claim(&claim).map_err(|_| SettlementError::Stale)?;
                for m in &self.outputs {
                    s.push_for(&claim.source_keys[0], m)?;
                }
                s.failures.remove(&claim.source_keys[0]);
                s.completed.extend(claim.source_keys.iter().cloned());
                s.active = None;
                Ok((s, ()))
            },
        )
        .await
        .map_err(|e| match e {
            SettlementError::Store(_) => SettlementError::CommitUnknown,
            other => other,
        })
    }
}
impl State {
    pub(super) fn is_active(&self, source: &str, lease_id: &str) -> bool {
        self.active.as_ref().is_some_and(|a| {
            a.key == source && a.lease_id == lease_id && a.until > SystemTime::now()
        })
    }
    /// 重新读取持久化来源。不能信任调用方拼装的 Claim.events 或模型给出的目标。
    pub(super) fn push_for(&mut self, source: &str, m: &Message) -> Result<(), WriteError> {
        use crate::{async_delivery::outbox::Target, delivery::Route};
        let event = &self
            .inbox
            .iter()
            .find(|a| a.source.key == source)
            .ok_or(WriteError::Invalid)?
            .event;
        let route: Route =
            serde_json::from_slice(&event.source_metadata).map_err(|_| WriteError::Invalid)?;
        if event.agent_id != m.agent_id
            || route.ordering_key(&event.agent_id) != m.ordering_key()
            || route.sender_id != m.delivery_metadata.sender_id
            || event
                .kind
                .session_id()
                .or_else(|| self.timer_sessions.get(source).map(String::as_str))
                != Some(m.session_id.as_str())
        {
            return Err(WriteError::Invalid);
        }
        let timer = match &event.kind {
            EventKind::ScheduleFire | EventKind::FollowUpFire => {
                let v: serde_json::Value =
                    serde_json::from_slice(&event.payload).map_err(|_| WriteError::Invalid)?;
                Some((
                    event.event_id.clone(),
                    v["timer_id"]
                        .as_str()
                        .ok_or(WriteError::Invalid)?
                        .to_owned(),
                ))
            }
            EventKind::ApprovalReply {
                session_id,
                call_id,
            } => {
                // 通过原挂起调用恢复定时来源，不能采信回调的自报字段。
                self.rows.iter().find(|r| &r.message.session_id==session_id &&
                    matches!(&r.message.target,Target::ImCard{call_id:id,..} if id==call_id))
                    .ok_or(WriteError::Invalid)?.timer.clone()
            }
            _ => None,
        };
        if let Some(prev) = self
            .rows
            .iter()
            .find(|r| r.message.message_id == m.message_id)
            && (prev.timer != timer || prev.origin.as_deref() != Some(source))
        {
            return Err(WriteError::Conflict);
        }
        let index = self.rows.len();
        self.push(m)?;
        if let Some(row) = self.rows.get_mut(index) {
            row.timer = timer;
            row.origin = Some(source.to_owned());
        }
        Ok(())
    }

    fn check_claim(&self, c: &Claim) -> Result<(), StoreError> {
        let a = self.active.as_ref().ok_or(StoreError)?;
        if a.lease_id != c.lease_id
            || a.until <= SystemTime::now()
            || c.source_keys.as_slice() != std::slice::from_ref(&a.key)
            || self
                .timer_sessions
                .get(&a.key)
                .is_some_and(|s| *s != c.execution_session_id)
        {
            return Err(StoreError);
        }
        Ok(())
    }
}

impl InboxConsumer for Queues {
    type Error = StoreError;
    type Tx = MockTx;
    async fn claim(&self, agent: &str) -> Result<Option<Claim>, StoreError> {
        if agent != self.instance.agent_id {
            return Err(StoreError);
        }
        let state = self.state().await?;
        if state.inbox.len() == state.completed.len() {
            return Ok(None);
        }
        change(&self.bucket, &self.id, |current: Option<State>| {
            let mut s = current.ok_or(StoreError)?;
            let now = SystemTime::now();
            if s.active.as_ref().is_some_and(|a| a.until > now) {
                return Ok((s, None));
            }
            let pending = s
                .inbox
                .iter()
                .filter(|a| !s.completed.contains(&a.source.key))
                .filter(|a| !matches!(s.failures.get(&a.source.key),Some(ExecutionFailure::RetryAt(at)) if *at>now));
            let Some(item) = pending.min_by_key(|a| {
                !matches!(
                    a.event.kind,
                    EventKind::ScheduleFire | EventKind::FollowUpFire
                )
            }) else {
                return Ok((s, None));
            };
            // 本地宿主在领取事务中分配执行会话，不信任后到的 Sender 或模型输出。
            let execution_session_id = match item.event.kind.session_id() {
                Some(id) => id.to_owned(),
                None => s.timer_sessions.entry(item.source.key.clone())
                    .or_insert_with(|| format!("new-{}", item.source.key)).clone(),
            };
            s.claims += 1;
            let lease_id = format!("worker-{}", s.claims);
            s.active = Some(Active {
                lease_id: lease_id.clone(),
                key: item.source.key.clone(),
                until: now + self.lease,
            });
            let claim = Claim {
                agent_id: agent.to_owned(),
                lease_id,
                execution_session_id,
                source_keys: vec![item.source.key.clone()],
                events: vec![item.event.clone()],
            };
            Ok((s, Some(claim)))
        })
        .await
    }
    async fn renew(&self, c: &Claim) -> Result<(), StoreError> {
        if c.agent_id != self.instance.agent_id {
            return Err(StoreError);
        }
        change(&self.bucket, &self.id, |current: Option<State>| {
            let mut s = current.ok_or(StoreError)?;
            s.check_claim(c)?;
            s.active.as_mut().ok_or(StoreError)?.until = SystemTime::now() + self.lease;
            Ok((s, ()))
        })
        .await
    }
    async fn complete(&self, tx: &mut MockTx, c: &Claim) -> Result<(), StoreError> {
        if !self.same_queue(&tx.queue)
            || c.agent_id != self.instance.agent_id
            || tx.completion.is_some()
        {
            tx.failed = true;
            return Err(StoreError);
        }
        tx.completion = Some(c.clone());
        Ok(())
    }
    async fn fail(&self, c: &Claim, reason: ExecutionFailure) -> Result<(), StoreError> {
        if c.agent_id != self.instance.agent_id {
            return Err(StoreError);
        }
        change(&self.bucket, &self.id, |current: Option<State>| {
            let mut s = current.ok_or(StoreError)?;
            s.check_claim(c)?;
            let key = c.source_keys[0].clone();
            s.failures.insert(key.clone(), reason);
            if !matches!(reason, ExecutionFailure::RetryAt(_)) {
                s.completed.insert(key);
            }
            s.active = None;
            Ok((s, ()))
        })
        .await
    }
}

impl OutboxWriter for Queues {
    type Tx = MockTx;
    async fn enqueue(&self, tx: &mut MockTx, output: WorkerOutput) -> Result<(), WriteError> {
        if !self.same_queue(&tx.queue)
            || self.instance.agent_id != output.context.agent_id
            || self.instance.tenant_id != output.context.delivery_metadata.tenant_id
        {
            tx.failed = true;
            return Err(WriteError::Invalid);
        }
        let message = Message::try_from(output).inspect_err(|_| tx.failed = true)?;
        tx.outputs.push(message);
        Ok(())
    }
}

impl Queues {
    pub async fn failure(&self, source: &str) -> Result<Option<ExecutionFailure>, StoreError> {
        Ok(self.state().await?.failures.get(source).copied())
    }
}
