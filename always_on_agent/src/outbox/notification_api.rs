//! 主动通知 HTTP 入口（POST /notifications）的纯函数装配。
//!
//! agent_id 来自可信绑定（鉴权层）；请求体只携带会话与消息字段；目标固定为 ImMessage
//! （通知白名单）。错误映射：
//! 400 invalid_message / 403 forbidden / 429 rate_limited /
//! 503 storage_unavailable、commit_unknown（可重试）。

use super::notification::{CheckedNotificationWriter, SendOutcome};
use super::store::OutboxError;
use super::{Message, Target};
use crate::inbox::json::Json;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

fn response(status: u16, fields: Vec<(&'static str, Json)>) -> ApiResponse {
    ApiResponse {
        status,
        body: Json::Object(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
            .canonical(),
    }
}

fn error(status: u16, code: &'static str, retryable: bool) -> ApiResponse {
    response(
        status,
        vec![
            ("error", Json::String(code.into())),
            ("retryable", Json::Bool(retryable)),
        ],
    )
}

pub fn error_response<E>(err: &OutboxError<E>) -> ApiResponse {
    match err {
        OutboxError::InvalidMessage(_) => error(400, "invalid_message", false),
        OutboxError::Forbidden(_) => error(403, "forbidden", false),
        OutboxError::RateLimited => error(429, "rate_limited", true),
        OutboxError::CommitUnknown => error(503, "commit_unknown", true),
        OutboxError::Storage(_) => error(503, "storage_unavailable", true),
        OutboxError::LeaseFenced | OutboxError::NotFound | OutboxError::InvalidState => {
            error(500, "internal", false)
        }
    }
}

/// 处理一次通知请求。`agent_id` 为鉴权层解析出的可信绑定。
pub async fn handle_send<E, W>(writer: &W, agent_id: &str, body: &[u8]) -> ApiResponse
where
    W: CheckedNotificationWriter<Error = OutboxError<E>>,
{
    let request = match Json::parse(body) {
        Ok(value) => value,
        Err(_) => return error(400, "invalid_message", false),
    };
    if request.as_object().is_none() {
        return error(400, "invalid_message", false);
    }
    let field = |key: &str| request.str_field(key).unwrap_or_default().to_owned();
    let session_id = field("session_id");
    let message_id = field("message_id");
    // thread_id 缺省 / 空串均表示「会话本身」（投递契约：线程缺失用明确空值表示，
    // 不得用执行会话 ID 替代）。
    let thread_id = field("thread_id");
    let Some(payload) = request.get("payload") else {
        return error(400, "invalid_message", false);
    };
    if payload.as_object().is_none() {
        return error(400, "invalid_message", false);
    }
    let message = Message {
        agent_id: agent_id.to_owned(),
        session_id,
        message_id,
        target: Target::ImMessage { thread_id },
        payload: payload.canonical(),
    };
    match writer.send_checked(message).await {
        Ok(SendOutcome::Accepted { seq }) => {
            let mut buf = Vec::new();
            buf.extend_from_slice(b"{\"status\":\"accepted\",\"duplicate\":false,\"seq\":");
            buf.extend_from_slice(seq.to_string().as_bytes());
            buf.push(b'}');
            ApiResponse {
                status: 202,
                body: buf,
            }
        }
        Ok(SendOutcome::Duplicate) => response(
            202,
            vec![
                ("status", Json::String("accepted".into())),
                ("duplicate", Json::Bool(true)),
            ],
        ),
        Err(error) => error_response(&error),
    }
}
