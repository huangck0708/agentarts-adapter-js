//! 拉取、合并、调用与结算。模型运行期间不持有数据库事务。

pub mod invocations;

use crate::async_delivery::inbox::InboxConsumer;
use crate::async_delivery::inbox::{Claim, ExecutionFailure};
use crate::async_delivery::outbox::{WorkerOutput, WriteError};
use crate::bucket::StoreError;
use crate::delivery::InstanceBound;
use crate::lakebase::{LakeBase, Transaction};

use crate::async_delivery::outbox::OutboxWriter;
use crate::session_log::SessionReader;
use invocations::InvokeAgent;
use std::time::{Duration, SystemTime};

/// 收发件接口使用同一存储通道类型；结算按「先入队输出，再完成输入」顺序执行。
/// 共享提交点仅在该通道支持多语句事务时成立；Data API 通道的 begin/commit 是空操作，
/// 两次写入是独立语句，靠幂等入队、租约围栏与 `settlement()` 核对收敛。
pub struct WorkerDependencies<Db, I, O, S, A>
where
    Db: SettlementWrites,
    I: InboxConsumer<Tx = Db::Tx>,
    O: OutboxWriter<Tx = Db::Tx>,
    S: SessionReader,
    A: InvokeAgent,
{
    pub database: Db,
    pub inbox: I,
    pub outbox: O,
    pub sessions: S,
    pub agent: A,
}

/// 写入响应也可能在并发冲突或网络故障下丢失，调用方须区分业务冲突、失租和存储故障。
#[derive(Debug, thiserror::Error)]
pub enum SettlementError {
    #[error("incomplete_transaction")]
    Invalid,
    /// 写入可能已经生效（包括响应丢失），此时不得返回 Store。
    #[error("commit_unknown")]
    CommitUnknown,
    #[error("stale_claim")]
    Stale,
    #[error(transparent)]
    Output(#[from] WriteError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// 结算写入通道。实现只需提供同一 LakeBase 通道的读写会话；trait 本身不保证共享
/// 提交点，调用方不得据此推断跨语句原子性（Data API 每条语句自动提交）。
pub trait SettlementWrites: LakeBase<Error = SettlementError> + InstanceBound {}

impl<Db, I, O, S, A> WorkerDependencies<Db, I, O, S, A>
where
    Db: SettlementWrites,
    I: InboxConsumer<Tx = Db::Tx>,
    I::Error: Into<SettlementError>,
    O: OutboxWriter<Tx = Db::Tx>,
    S: SessionReader,
    A: InvokeAgent,
{
    pub async fn settle(
        &self,
        claim: &Claim,
        output: Option<WorkerOutput>,
    ) -> Result<(), SettlementError> {
        let scope = self.database.instance();
        if scope != self.inbox.instance()
            || scope != self.outbox.instance()
            || scope.agent_id != claim.agent_id
        {
            return Err(SettlementError::Invalid);
        }
        let result = self.commit_claim(claim, output).await;
        // 所有确定未提交的失败都要释放执行位，包括 begin、写入和 commit 的失败。
        // 失租后归新持有者处理。提交结果不明时先查持久化状态，禁止另写失败。
        let failure = match &result {
            Ok(()) | Err(SettlementError::Stale | SettlementError::CommitUnknown) => return result,
            Err(SettlementError::Output(WriteError::Conflict)) => ExecutionFailure::Conflict,
            Err(SettlementError::Output(WriteError::Invalid)) => ExecutionFailure::InvalidOutput,
            Err(SettlementError::Invalid) => ExecutionFailure::ExecutionRejected,
            Err(SettlementError::Output(WriteError::Unavailable) | SettlementError::Store(_)) => {
                ExecutionFailure::RetryAt(SystemTime::now() + Duration::from_secs(10))
            }
        };
        self.inbox.fail(claim, failure).await.map_err(Into::into)?;
        result
    }

    async fn commit_claim(
        &self,
        claim: &Claim,
        output: Option<WorkerOutput>,
    ) -> Result<(), SettlementError> {
        if output
            .as_ref()
            .is_some_and(|o| o.context.session_id != claim.execution_session_id)
        {
            return Err(WriteError::Invalid.into());
        }
        let mut tx = self.database.begin().await?;
        let result = async {
            if let Some(message) = output {
                self.outbox.enqueue(&mut tx, message).await?;
            }
            self.inbox
                .complete(&mut tx, claim)
                .await
                .map_err(Into::into)
        }
        .await;
        match result {
            Ok(()) => tx.commit().await,
            Err(e) => {
                // 没有请求过 commit。回滚异常单独告警，不掩盖原始错误或跳过 fail。
                if let Err(rollback) = tx.rollback().await {
                    tracing::error!(error=%rollback, cause=%e, "settlement rollback failed");
                }
                Err(e)
            }
        }
    }
}
