//! 拉取、合并、调用与结算。模型运行期间不持有数据库事务。

pub mod invocations;

use crate::inbox::InboxConsumer;
use crate::lakebase::LakeBase;
use crate::outbox::OutboxWriter;
use crate::session_log::SessionReader;
use invocations::InvokeAgent;

/// 收发件接口共用同一事务类型。结算时应传入同一个事务实例。
pub struct WorkerDependencies<Db, I, O, S, A>
where
    Db: LakeBase,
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

#[cfg(test)]
mod tests;
