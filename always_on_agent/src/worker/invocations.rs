//! 同步调用执行端 `/invocations` 的接口。
//!
//! 调用客户端负责非流式 HTTP 传输。请求字段来自 [`Invocation`]：
//! `eventId` 取来源事件 ID，`sessionId` 取解析后的会话 ID
//! （任务类事件由来源事件 ID 派生），`prompt` 按事件类型取 `payload.text` 或
//! `payload.callback_event.text`。

/// 执行端接口路径。
///
/// 完整地址待联调确认后由调用客户端以常量定义。
pub const INVOCATIONS_PATH: &str = "/invocations";

/// 一轮同步 `/invocations` 调用需要的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// 来源事件 ID（`inbox_events.event_id`，text）。
    pub event_id: String,
    /// 本次执行使用的会话 ID；任务类事件按来源事件 ID 派生独立会话。
    pub session_id: String,
    /// 按事件类型提取的提示词。
    pub prompt: String,
}

pub trait InvokeAgent {
    type Error;

    /// 同步调用 `/invocations`。`Ok(())` 表示调用成功，
    /// worker 随后把对应的 Inbox 事件置为 `done`。
    fn invoke(
        &self,
        invocation: &Invocation,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}
