//! 按既定目标执行投递，维护重试、投递记录和回链。

use crate::correlation::{Anchor, CorrelationWriter};
use crate::outbox::{Message, OutboxConsumer};

#[derive(Debug, Clone)]
pub struct Receipt {
    pub remote_id: String,
    pub anchor: Option<Anchor>,
}

pub trait Connector {
    type Error;

    fn deliver(
        &self,
        message: &Message,
    ) -> impl Future<Output = Result<Receipt, Self::Error>> + Send;
}

pub trait Ledger {
    type Error;

    fn lookup(
        &self,
        agent_id: &str,
        message_id: &str,
    ) -> impl Future<Output = Result<Option<Receipt>, Self::Error>> + Send;
    fn record(
        &self,
        agent_id: &str,
        message_id: &str,
        receipt: Receipt,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub struct DispatcherDependencies<O: OutboxConsumer, C: CorrelationWriter, L: Ledger> {
    pub outbox: O,
    pub correlation: C,
    pub ledger: L,
}

#[cfg(test)]
mod tests;
