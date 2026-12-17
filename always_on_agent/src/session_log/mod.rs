//! 可追加的会话记录与时间点快照，供恢复和记忆提取使用。

use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionKey {
    pub agent_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub seq: u64,
    pub recorded_at: SystemTime,
    pub data: Vec<u8>,
}

pub trait SessionReader {
    type Error;

    fn snapshot(
        &self,
        key: &SessionKey,
        at: Option<SystemTime>,
    ) -> impl Future<Output = Result<Vec<SessionEvent>, Self::Error>> + Send;
}

pub trait SessionWriter {
    type Error;

    fn emit_event(
        &self,
        key: &SessionKey,
        expected_seq: u64,
        data: Vec<u8>,
    ) -> impl Future<Output = Result<SessionEvent, Self::Error>> + Send;
}

#[cfg(test)]
mod tests;
