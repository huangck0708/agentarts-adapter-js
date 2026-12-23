//! Outbox 崩溃恢复与周期清扫。
//!
//! - 租约过期的 dispatching -> ledger.maybe_sent：outbox 无 unknown 状态；
//!   「发送结果尚未与 ledger 核对」改道到 ledger。outbox 行保持 dispatching
//!   （阻塞同一 Agent，不被正常领取重新投递），只记录
//!   last_error='lease_expired_unverified'；既不得盲目重发也不得置 dead。
//!   ledger.maybe_sent 存在性守卫防止重复恢复重复计数。
//! - 发送预算耗尽的 pending -> dead(retry_budget_exhausted)：预算判定不依赖领取路径，
//!   故崩溃后也能收口。
//!
//! 两步在同一事务内执行；结果未知的后续核对走
//! [`super::store::OutboxConsumerExt::claim_unknown`] / `resolve_unknown`。

use super::store::{OutboxError, PgOutbox};
use crate::lakebase::{LakeBase, SqlTransaction, Statement, Transaction, Value};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxRecoveryReport {
    /// 改道到 ledger.maybe_sent 的过期 dispatching 行数。
    pub unknown_marked: u64,
    /// 预算耗尽被置 dead 的 pending 行数。
    pub budget_dead: u64,
}

// 复合语句：对「过期 dispatching 且尚无 ledger.maybe_sent」的 outbox 行，创建
// ledger.maybe_sent 并设置 outbox.last_error；返回新改道行数。fake 用单个 handler
// 实现复合语义；真实 PG 适配器须复核此 CTE 的快照可见性（数据修改 CTE 与主 UPDATE
// 共享语句快照，NOT EXISTS 针对插入前状态求值）。
const RECOVER_EXPIRED_DISPATCHING: &str = "WITH expired AS ( \
SELECT o.agent_id, o.stable_id, o.outbox_id, o.attempts FROM outbox.outbox_messages o \
WHERE o.status='dispatching' AND o.lease_expires_at <= $1 \
AND NOT EXISTS (SELECT 1 FROM outbox.ledger l WHERE l.agent_id=o.agent_id \
AND l.effect_type='outbox_delivery' AND l.stable_id=o.stable_id AND l.status='maybe_sent') \
), ins AS ( \
INSERT INTO outbox.ledger (agent_id, effect_type, stable_id, status, outbox_id, attempts, last_error, created_at, updated_at) \
SELECT agent_id,'outbox_delivery',stable_id,'maybe_sent',outbox_id,attempts,'lease_expired_unverified',$1,$1 FROM expired \
ON CONFLICT (agent_id, effect_type, stable_id) DO NOTHING RETURNING 1 \
) UPDATE outbox.outbox_messages SET last_error='lease_expired_unverified', updated_at=$1 \
WHERE status='dispatching' AND lease_expires_at <= $1 \
AND NOT EXISTS (SELECT 1 FROM outbox.ledger l WHERE l.agent_id=outbox_messages.agent_id \
AND l.effect_type='outbox_delivery' AND l.stable_id=outbox_messages.stable_id AND l.status='maybe_sent')";

const KILL_BUDGET_EXHAUSTED: &str = "UPDATE outbox.outbox_messages \
SET status='dead', last_error='retry_budget_exhausted', updated_at=$1 \
WHERE status='pending' AND attempts >= $2";

impl<Db> PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    pub async fn recover_expired(&self) -> Result<OutboxRecoveryReport, OutboxError<Db::Error>> {
        let now = self.clock_now();
        let mut tx = self.db().begin().await.map_err(OutboxError::Storage)?;
        let unknown_marked = tx
            .execute(Statement::new(
                "outbox.recover_expired_dispatching",
                RECOVER_EXPIRED_DISPATCHING,
                vec![Value::timestamp(now)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let budget_dead = tx
            .execute(Statement::new(
                "outbox.kill_budget_exhausted",
                KILL_BUDGET_EXHAUSTED,
                vec![
                    Value::timestamp(now),
                    Value::Int(i32::try_from(self.params().max_sends).unwrap_or(i32::MAX)),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        tx.commit().await.map_err(|_| OutboxError::CommitUnknown)?;
        Ok(OutboxRecoveryReport {
            unknown_marked,
            budget_dead,
        })
    }
}
