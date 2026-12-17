//! HTTP 和回调入口。来源适配、验签、归一化及回复反查在本模块实现。

use crate::correlation::CorrelationReader;
use crate::inbox::{EnqueueResult, InboxWriter};

/// 唤醒仅是提示，Worker 仍需从持久化队列补拉。
pub trait Wake {
    type Error;

    fn wake(&self, agent_id: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub struct HandlerDependencies<I: InboxWriter, C: CorrelationReader, W: Wake> {
    pub inbox: I,
    pub correlation: C,
    pub wake: W,
}

pub trait ApiHandler {
    type Request;
    type Error;

    /// 仅在持久化成功或确认重复后返回成功结果。
    fn handle(
        &self,
        request: Self::Request,
    ) -> impl Future<Output = Result<EnqueueResult, Self::Error>> + Send;
}

#[cfg(test)]
mod tests;
