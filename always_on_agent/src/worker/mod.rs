//! 每次领取一条 Inbox 事件，同步调用执行端并回写 Inbox 状态。
//!
//! Worker 通过 `InboxConsumer` 的单条领取与结算接口对接 Inbox，成功结算使用 LakeBase
//! 事务；不合并、不审批、不直接写 Outbox。调用执行端期间不持有数据库事务；结算提交
//! 结果未知时只重试结算，不会再次调用执行端。

pub mod invocations;

use crate::inbox::json::Json;
use crate::inbox::{Claim, ClaimedEvent, EventKind, InboxConsumer, Settlement, is_task_session};
use crate::lakebase::{LakeBase, Transaction};
use invocations::{Invocation, InvokeAgent};
use std::fmt::Display;

/// 任务类事件执行会话 ID 的前缀（保留命名空间，定义见 [`crate::inbox`]）。
pub use crate::inbox::TASK_SESSION_PREFIX;

/// 结算失败后的最大尝试次数。只重试结算，不重复调用执行端。
const MAX_SETTLE_ATTEMPTS: u32 = 3;

const MISSING_SESSION_ID: &str = "missing session_id";
const RESERVED_SESSION_ID: &str = "session_id uses reserved task namespace";
const INVALID_PAYLOAD_TEXT: &str = "payload.text must be a string";
const INVALID_CALLBACK_TEXT: &str = "payload.callback_event.text must be a string";

/// 任务类事件（trigger / schedule_fire / followup_fire）的执行会话 ID。
///
/// 每次到期使用独立会话；由来源事件 ID 派生，重放同一事件时保持不变。
pub fn task_session_id(event_id: &str) -> String {
    format!("{TASK_SESSION_PREFIX}-{event_id}")
}

/// 一次领取处理的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    Idle,
    Done,
    Failed,
}

pub struct Worker<Db, I, A> {
    db: Db,
    inbox: I,
    agent: A,
}

impl<Db, I, A> Worker<Db, I, A> {
    pub fn new(db: Db, inbox: I, agent: A) -> Self {
        Self { db, inbox, agent }
    }
}

impl<Db, I, A> Worker<Db, I, A>
where
    Db: LakeBase + Sync,
    I: InboxConsumer<Tx = Db::Tx> + Sync,
    I::Error: From<Db::Error>,
    A: InvokeAgent + Sync,
    A::Error: Display,
{
    /// 领取并处理一条事件。队列为空时不调用执行端并返回 [`RunResult::Idle`]。
    pub async fn run_once(&self, agent_id: &str) -> Result<RunResult, I::Error> {
        let Some(claim) = self.inbox.claim_one(agent_id).await? else {
            return Ok(RunResult::Idle);
        };
        // claim_one 保证恰好一条事件；空领取视为本轮无事可做。
        debug_assert_eq!(claim.events.len(), 1, "claim_one must return one event");
        let Some(claimed) = claim.events.first() else {
            return Ok(RunResult::Idle);
        };

        let invocation = match build_invocation(claimed) {
            Ok(invocation) => invocation,
            Err(reason) => {
                self.inbox.fail(&claim, reason).await?;
                return Ok(RunResult::Failed);
            }
        };

        match self.agent.invoke(&invocation).await {
            Ok(()) => self.settle(&claim).await,
            Err(error) => {
                self.inbox.fail(&claim, &error.to_string()).await?;
                Ok(RunResult::Failed)
            }
        }
    }

    /// 结算已成功执行的事件。结算失败后按事件 ID 与租约令牌核对库中状态：
    /// 已落 `done` 则结束，仍归本次领取则只重试结算，租约已失效则返回错误。
    /// 任何分支都不会再次调用执行端。
    async fn settle(&self, claim: &Claim) -> Result<RunResult, I::Error> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let error = match self.complete_once(claim).await {
                Ok(()) => return Ok(RunResult::Done),
                Err(error) => error,
            };
            match self.inbox.settlement(claim).await? {
                Settlement::Completed => return Ok(RunResult::Done),
                Settlement::Owned if attempt < MAX_SETTLE_ATTEMPTS => continue,
                Settlement::Owned | Settlement::Lost => return Err(error),
            }
        }
    }

    /// 在调用者事务中完成事件并提交；失败时回滚事务。
    async fn complete_once(&self, claim: &Claim) -> Result<(), I::Error> {
        let mut tx = self.db.begin().await?;
        if let Err(error) = self.inbox.complete(&mut tx, claim).await {
            let _ = tx.rollback().await;
            return Err(error);
        }
        tx.commit().await?;
        Ok(())
    }
}

fn build_invocation(claimed: &ClaimedEvent) -> Result<Invocation, &'static str> {
    Ok(Invocation {
        event_id: claimed.event.event_id.clone(),
        session_id: session_id(claimed)?,
        prompt: prompt_text(&claimed.event.kind, &claimed.event.payload)?,
    })
}

/// 解析会话 ID：普通消息与审批必须带非空会话，且不得占用任务保留命名空间
/// （入队已拒绝，此处兜底拦截历史遗留或绕过入队的行）；任务类事件派生独立会话。
fn session_id(claimed: &ClaimedEvent) -> Result<String, &'static str> {
    match claimed.event.kind.session_id() {
        Some(session_id) if session_id.trim().is_empty() => Err(MISSING_SESSION_ID),
        Some(session_id) if is_task_session(session_id) => Err(RESERVED_SESSION_ID),
        Some(session_id) => Ok(session_id.to_owned()),
        None => Ok(task_session_id(&claimed.event.event_id)),
    }
}

/// 按事件类型提取提示词：定时与跟进事件读 `payload.callback_event.text`，
/// 其余事件读 `payload.text`。
fn prompt_text(kind: &EventKind, payload: &[u8]) -> Result<String, &'static str> {
    let task = matches!(kind, EventKind::ScheduleFire | EventKind::FollowUpFire);
    let reason = if task {
        INVALID_CALLBACK_TEXT
    } else {
        INVALID_PAYLOAD_TEXT
    };
    let payload = Json::parse(payload).map_err(|_| reason)?;
    let text = if task {
        payload
            .get("callback_event")
            .and_then(|callback| callback.str_field("text"))
    } else {
        payload.str_field("text")
    };
    text.map(str::to_owned).ok_or(reason)
}

#[cfg(test)]
mod tests;
