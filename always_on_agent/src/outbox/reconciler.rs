//! 「已发送但结果未知」的对账循环（Outbox 契约 §结果未知 / P1-5）。
//!
//! 投递方在远端超时/断连时调用 [`OutboxConsumerExt::mark_unknown`]：
//! outbox 行保持 `dispatching`（阻塞该 Agent 的新领取），同时向 ledger 写入
//! `maybe_sent`。之后必须由对账方查询远端台账并给出结论，否则该 Agent 会永久阻塞。
//!
//! 本模块提供可驱动的一步对账 [`UnknownReconciler::reconcile_once`] 与批量维护
//! [`UnknownReconciler::maintain_once`]：
//! - 远端确认已送达 → outbox `done` + 回执；
//! - 远端确认未发送 → outbox 回到 `pending` 立即重排；
//! - 查询失败（网络/限流）→ 保持 `maybe_sent`；只有超过 `unknown_ttl` 才置 `dead`
//!   （`reconcile_timeout`），避免一次远端抖动就把消息判死。
//!
//! 兼容假设：outbox 无 `unknown` 状态，未知语义完全由 ledger 的 `maybe_sent` 承载；
//! `claim_unknown` 在 ledger 行上取租约，因此多副本对账不会重复处理同一条结论。
//! 常驻调度（定时器/守护循环）属于宿主职责：`agent-runtime` 目前是桩，模块只暴露
//! 可被宿主或测试调用的单步/批量接口。

use super::OutboxConsumerExt;
use super::store::{OutboxError, PgOutbox, UnknownResolution};
use crate::lakebase::{LakeBase, SqlTransaction, Statement, Transaction, Value};
use std::fmt;
use std::future::Future;
use std::time::{Duration, SystemTime};

/// 远端台账里的一条回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteReceipt {
    /// 远端消息 id（写回 outbox.provider_message_id）。
    pub remote_id: String,
    /// 回执引用（并入 correlation，便于审计）。
    pub receipt_ref: String,
}

/// 远端消息台账查询缝：按 `(agent_id, message_id)` 判断消息是否已发出。
///
/// 返回 `Ok(None)` 表示远端确认「没有这条消息」；`Err` 表示查询本身失败（未知仍未知）。
pub trait RemoteLedger {
    type Error: fmt::Display;

    fn lookup(
        &self,
        agent_id: &str,
        message_id: &str,
    ) -> impl Future<Output = Result<Option<RemoteReceipt>, Self::Error>> + Send;
}

/// 一次对账动作的结果（用于观测与宿主停止条件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// 没有待对账的 ledger 行。
    Idle,
    Delivered {
        seq: u64,
    },
    NotSent {
        seq: u64,
    },
    /// 远端查询失败且未超时：保留 maybe_sent，留待下一轮。
    Deferred {
        seq: u64,
        reason: String,
    },
    /// 超过 unknown_ttl 仍无法确认：置 dead。
    Abandoned {
        seq: u64,
    },
}

const SELECT_UPDATED_AT: &str = "SELECT updated_at FROM outbox.outbox_messages \
WHERE agent_id=$1 AND outbox_id=$2";

/// 单次维护最多处理的对账条数，避免远端持续失败时长占调度线程。
const MAX_RECONCILE_PER_TICK: usize = 64;

/// 结果未知的对账器：持有 outbox 存储与放弃阈值。
pub struct UnknownReconciler<Db> {
    outbox: PgOutbox<Db>,
    unknown_ttl: Duration,
}

impl<Db> UnknownReconciler<Db> {
    /// 默认 30 分钟：足够覆盖远端回执延迟，又不至于让 Agent 长期停摆。
    pub const DEFAULT_UNKNOWN_TTL: Duration = Duration::from_secs(30 * 60);

    pub fn new(outbox: PgOutbox<Db>) -> Self {
        Self::with_unknown_ttl(outbox, Self::DEFAULT_UNKNOWN_TTL)
    }

    pub fn with_unknown_ttl(outbox: PgOutbox<Db>, unknown_ttl: Duration) -> Self {
        Self {
            outbox,
            unknown_ttl,
        }
    }

    pub fn outbox(&self) -> &PgOutbox<Db> {
        &self.outbox
    }

    pub fn unknown_ttl(&self) -> Duration {
        self.unknown_ttl
    }
}

impl<Db> UnknownReconciler<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    /// 处理至多一条结果未知的投递；无待办时返回 [`ReconcileOutcome::Idle`]。
    pub async fn reconcile_once<R>(
        &self,
        ledger: &R,
        agent_id: &str,
    ) -> Result<ReconcileOutcome, OutboxError<Db::Error>>
    where
        R: RemoteLedger,
        R::Error: Send,
    {
        let Some(delivery) = self.outbox.claim_unknown(agent_id).await? else {
            return Ok(ReconcileOutcome::Idle);
        };
        let seq = delivery.seq;
        let agent = delivery.message.agent_id.clone();
        let message_id = delivery.message.message_id.clone();

        match ledger.lookup(&agent, &message_id).await {
            Ok(Some(receipt)) => {
                self.outbox
                    .resolve_unknown(
                        &delivery,
                        UnknownResolution::Delivered {
                            remote_id: receipt.remote_id,
                            receipt_ref: receipt.receipt_ref,
                        },
                    )
                    .await?;
                Ok(ReconcileOutcome::Delivered { seq })
            }
            Ok(None) => {
                self.outbox
                    .resolve_unknown(&delivery, UnknownResolution::NotSent)
                    .await?;
                Ok(ReconcileOutcome::NotSent { seq })
            }
            Err(error) => {
                // 查询失败不等于未发送：只有超过 TTL 才放弃，否则保留 maybe_sent。
                let since = self.unknown_since(&agent, seq).await?;
                let expired = since
                    .and_then(|at| self.outbox.clock_now().duration_since(at).ok())
                    .map(|age| age >= self.unknown_ttl)
                    .unwrap_or(false);
                if expired {
                    self.outbox
                        .resolve_unknown(
                            &delivery,
                            UnknownResolution::Dead {
                                reason: "reconcile_timeout".to_owned(),
                            },
                        )
                        .await?;
                    return Ok(ReconcileOutcome::Abandoned { seq });
                }
                // 查询失败：释放本次核对租约，保留 maybe_sent 供下一轮重新领取
                // （否则 lease_token 占用会使后续 claim_unknown 永远领不到该行）。
                self.outbox.release_unknown(&delivery).await?;
                Ok(ReconcileOutcome::Deferred {
                    seq,
                    reason: error.to_string(),
                })
            }
        }
    }

    /// 连续对账直到无事可做、查询失败或达到单轮上限。
    ///
    /// 返回本轮处理过的动作（不含 Idle）；`Deferred` 表示远端仍不可用，宿主应稍后重试。
    /// B9/C1：本期不做租约过期回收（recover_expired 已删除）；结果未知仅由投递方
    /// 显式 mark_unknown 改道 ledger.maybe_sent 后进入对账队列。
    pub async fn maintain_once<R>(
        &self,
        ledger: &R,
        agent_id: &str,
    ) -> Result<Vec<ReconcileOutcome>, OutboxError<Db::Error>>
    where
        R: RemoteLedger,
        R::Error: Send,
    {
        let mut outcomes = Vec::new();
        for _ in 0..MAX_RECONCILE_PER_TICK {
            let outcome = self.reconcile_once(ledger, agent_id).await?;
            match outcome {
                ReconcileOutcome::Idle | ReconcileOutcome::Deferred { .. } => {
                    outcomes.push(outcome);
                    break;
                }
                other => outcomes.push(other),
            }
        }
        Ok(outcomes)
    }

    /// outbox 行最后一次状态更新时间（未知等待时长从 mark_unknown 起算）。按 outbox_id 定位。
    async fn unknown_since(
        &self,
        agent_id: &str,
        outbox_id: u64,
    ) -> Result<Option<SystemTime>, OutboxError<Db::Error>> {
        let mut tx = self
            .outbox
            .db()
            .begin()
            .await
            .map_err(OutboxError::Storage)?;
        let rows = tx
            .query(Statement::new(
                "outbox.select_updated_at",
                SELECT_UPDATED_AT,
                vec![Value::text(agent_id), Value::BigInt(outbox_id as i64)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        tx.commit().await.map_err(|_| OutboxError::CommitUnknown)?;
        Ok(rows.first().and_then(|row| row.timestamp(0)))
    }
}
