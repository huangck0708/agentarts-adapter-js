//! 从会话日志提取跨会话偏好和任务信息，维护长期记忆。

use crate::session_log::{SessionEvent, SessionKey};

pub trait Memory {
    type Error;

    fn capture(
        &self,
        key: &SessionKey,
        events: &[SessionEvent],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn recall(
        &self,
        agent_id: &str,
        query: &str,
    ) -> impl Future<Output = Result<Vec<String>, Self::Error>> + Send;
    fn dream(&self, agent_id: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[cfg(test)]
mod tests;
