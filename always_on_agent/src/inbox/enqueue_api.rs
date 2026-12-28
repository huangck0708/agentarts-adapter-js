//! 入队 HTTP 语义的纯函数层（装配归 Handler；此处不引入 web 框架）。请求体为 JSON；
//! `agent_id` 与 `id_scope` 来自 Handler 的可信绑定，不接受体内自报。
//!
//! 状态码映射：202 accepted/duplicate；400 invalid_event / unexpected_session；
//! 409 idempotency_conflict / decision_conflict（retryable:false）；
//! 503 commit_unknown / storage_unavailable（retryable:true）。

use super::content::source_type_allowed;
use super::json::{Json, write_json_string};
use super::store::{InboxError, ScopedInboxWriter};
use super::{EnqueueResult, Event, EventKind};
use crate::lakebase::time::parse_rfc3339;
use std::collections::BTreeMap;
use std::time::SystemTime;

/// 请求体上限（128 MiB）：解析前先拒超长 body，避免大载荷把单次入队拖垮并占满 worker。
const MAX_BODY_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

fn response(status: u16, fields: Vec<(&str, Json)>) -> ApiResponse {
    let map: BTreeMap<String, Json> = fields
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    ApiResponse {
        status,
        body: Json::Object(map).canonical(),
    }
}

fn error_body(
    code: &str,
    retryable: Option<bool>,
    detail: Option<&str>,
) -> Vec<(&'static str, Json)> {
    let mut fields: Vec<(&'static str, Json)> = vec![("error", Json::String(code.to_owned()))];
    if let Some(retryable) = retryable {
        fields.push(("retryable", Json::Bool(retryable)));
    }
    if let Some(detail) = detail {
        fields.push(("detail", Json::String(detail.to_owned())));
    }
    fields
}

/// 错误 → HTTP 响应映射（装配层与测试复用）。
pub fn error_response<E>(error: &InboxError<E>) -> ApiResponse {
    match error {
        InboxError::InvalidEvent(detail) => {
            response(400, error_body("invalid_event", None, Some(detail)))
        }
        InboxError::UnexpectedSession => {
            response(400, error_body("unexpected_session", None, None))
        }
        InboxError::IdempotencyConflict => {
            response(409, error_body("idempotency_conflict", Some(false), None))
        }
        InboxError::DecisionConflict => {
            response(409, error_body("decision_conflict", Some(false), None))
        }
        InboxError::BudgetExhausted => {
            response(409, error_body("retry_budget_exhausted", Some(false), None))
        }
        InboxError::CommitUnknown => response(503, error_body("commit_unknown", Some(true), None)),
        InboxError::Storage(_) => {
            response(503, error_body("storage_unavailable", Some(true), None))
        }
        InboxError::LeaseFenced | InboxError::NotFound => {
            response(500, error_body("internal", None, None))
        }
    }
}

fn invalid(detail: &'static str) -> ApiResponse {
    response(400, error_body("invalid_event", None, Some(detail)))
}

/// 解析入队请求并写入 Inbox。`now` 由装配层时钟提供（created_at 默认值）。
pub async fn handle_enqueue<E, W>(
    writer: &W,
    agent_id: &str,
    body: &[u8],
    id_scope: &str,
    now: SystemTime,
) -> ApiResponse
where
    W: ScopedInboxWriter<Error = InboxError<E>>,
{
    if agent_id.is_empty() {
        return invalid("empty agent binding");
    }
    if body.len() > MAX_BODY_BYTES {
        return invalid("body too large");
    }
    let request = match Json::parse(body) {
        Ok(value) => value,
        Err(_) => return invalid("body must be JSON"),
    };
    if request.as_object().is_none() {
        return invalid("body must be object");
    }
    let event_id = match request.str_field("event_id") {
        Some(value) if !value.is_empty() => value.to_owned(),
        _ => return invalid("missing event_id"),
    };
    let event_type = match request.str_field("event_type") {
        Some(value) => value,
        None => return invalid("missing event_type"),
    };
    let session_field = request.get("session_id");
    let session_text = session_field.and_then(Json::as_str);
    let kind = match event_type {
        "user_message" | "mention" => {
            let Some(session_id) = session_text.filter(|value| !value.is_empty()) else {
                return invalid("missing session_id");
            };
            if event_type == "user_message" {
                EventKind::UserMessage {
                    session_id: session_id.to_owned(),
                }
            } else {
                EventKind::Mention {
                    session_id: session_id.to_owned(),
                }
            }
        }
        "approval_reply" => {
            let Some(session_id) = session_text.filter(|value| !value.is_empty()) else {
                return invalid("missing session_id");
            };
            // 兼容仓内审批样例：顶层 call_id 缺省时回退取 payload.call_id（可信回链核对）。
            let payload_call = request
                .get("payload")
                .and_then(|value| value.str_field("call_id"))
                .filter(|v| !v.is_empty());
            let Some(call_id) = request
                .str_field("call_id")
                .filter(|v| !v.is_empty())
                .or(payload_call)
            else {
                return invalid("missing call_id");
            };
            EventKind::ApprovalReply {
                session_id: session_id.to_owned(),
                call_id: call_id.to_owned(),
            }
        }
        // I1：Trigger 经 Handler 路径接受；与 fire 一样不得携带执行会话。
        "trigger" => {
            if matches!(session_field, Some(value) if !matches!(value, Json::Null)) {
                return error_response(&InboxError::<E>::UnexpectedSession);
            }
            EventKind::Trigger
        }
        "schedule_fire" | "followup_fire" => {
            // fire 事件不得携带执行会话（含空字符串）；null 视为未携带。
            if matches!(session_field, Some(value) if !matches!(value, Json::Null)) {
                return error_response(&InboxError::<E>::UnexpectedSession);
            }
            if event_type == "schedule_fire" {
                EventKind::ScheduleFire
            } else {
                EventKind::FollowUpFire
            }
        }
        _ => return invalid("unsupported event_type"),
    };
    // I2：用户消息/@ 允许 im|web（集合成员判定，非单值相等）。
    let source_type = match request.str_field("source_type") {
        Some(value) if source_type_allowed(&kind, value) => value.to_owned(),
        _ => return invalid("missing or mismatched source_type"),
    };
    let payload = match request.get("payload") {
        Some(value) if value.as_object().is_some() => value.canonical(),
        _ => return invalid("payload must be object"),
    };
    let source_metadata = match request.get("source_metadata") {
        Some(value) if value.as_object().is_some() => value.canonical(),
        None => b"{}".to_vec(),
        Some(_) => return invalid("source_metadata must be object"),
    };
    let created_at = match request.str_field("created_at") {
        Some(text) => match parse_rfc3339(text) {
            Some(time) => time,
            None => return invalid("invalid created_at"),
        },
        None => now,
    };

    let event = Event {
        agent_id: agent_id.to_owned(),
        event_id: event_id.clone(),
        kind,
        source_type,
        source_metadata,
        created_at,
        payload,
    };
    match writer.enqueue_scoped(event, id_scope).await {
        Ok(result) => {
            let duplicate = matches!(result, EnqueueResult::Duplicate);
            let mut body = Vec::new();
            body.extend_from_slice(b"{\"event_id\":");
            write_json_string(&mut body, &event_id);
            body.extend_from_slice(b",\"status\":\"accepted\",\"duplicate\":");
            body.extend_from_slice(if duplicate { b"true" } else { b"false" });
            body.push(b'}');
            ApiResponse { status: 202, body }
        }
        Err(error) => error_response(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::store::InboxError;
    use std::convert::Infallible;
    use std::time::UNIX_EPOCH;

    struct StubWriter {
        result: Result<EnqueueResult, InboxError<Infallible>>,
    }

    impl ScopedInboxWriter for StubWriter {
        type Error = InboxError<Infallible>;

        async fn enqueue_scoped(
            &self,
            _event: Event,
            _id_scope: &str,
        ) -> Result<EnqueueResult, Self::Error> {
            match &self.result {
                Ok(EnqueueResult::Accepted) => Ok(EnqueueResult::Accepted),
                Ok(EnqueueResult::Duplicate) => Ok(EnqueueResult::Duplicate),
                Err(InboxError::IdempotencyConflict) => Err(InboxError::IdempotencyConflict),
                Err(InboxError::DecisionConflict) => Err(InboxError::DecisionConflict),
                Err(InboxError::CommitUnknown) => Err(InboxError::CommitUnknown),
                Err(InboxError::InvalidEvent(detail)) => Err(InboxError::InvalidEvent(detail)),
                _ => Err(InboxError::CommitUnknown),
            }
        }
    }

    fn writer(result: Result<EnqueueResult, InboxError<Infallible>>) -> StubWriter {
        StubWriter { result }
    }

    async fn call(writer: &StubWriter, body: &str) -> ApiResponse {
        handle_enqueue(writer, "agent-1", body.as_bytes(), "scope", UNIX_EPOCH).await
    }

    #[test]
    fn accepted_and_duplicate_responses() {
        let body = r#"{"event_id":"e1","event_type":"user_message","session_id":"s","source_type":"im","payload":{"text":"hi"}}"#;
        let accepted = futures_lite_block_on(call(&writer(Ok(EnqueueResult::Accepted)), body));
        assert_eq!(accepted.status, 202);
        assert_eq!(
            String::from_utf8(accepted.body).unwrap(),
            r#"{"event_id":"e1","status":"accepted","duplicate":false}"#
        );
        let duplicate = futures_lite_block_on(call(&writer(Ok(EnqueueResult::Duplicate)), body));
        assert!(
            String::from_utf8(duplicate.body)
                .unwrap()
                .contains("\"duplicate\":true")
        );
    }

    #[test]
    fn fire_with_session_is_unexpected_session() {
        for session in [r#""""#, r#""s""#] {
            let body = format!(
                r#"{{"event_id":"e1","event_type":"schedule_fire","session_id":{session},"source_type":"timer","payload":{{}}}}"#
            );
            let response = futures_lite_block_on(call(&writer(Ok(EnqueueResult::Accepted)), &body));
            assert_eq!(response.status, 400);
            assert!(
                String::from_utf8(response.body)
                    .unwrap()
                    .contains("unexpected_session")
            );
        }
    }

    #[test]
    fn conflict_and_unknown_commit_mapping() {
        let body = r#"{"event_id":"e1","event_type":"user_message","session_id":"s","source_type":"im","payload":{}}"#;
        let conflict =
            futures_lite_block_on(call(&writer(Err(InboxError::IdempotencyConflict)), body));
        assert_eq!(conflict.status, 409);
        assert!(
            String::from_utf8(conflict.body)
                .unwrap()
                .contains("\"retryable\":false")
        );
        let unknown = futures_lite_block_on(call(&writer(Err(InboxError::CommitUnknown)), body));
        assert_eq!(unknown.status, 503);
        assert!(
            String::from_utf8(unknown.body)
                .unwrap()
                .contains("commit_unknown")
        );
    }

    #[test]
    fn malformed_requests_are_400() {
        for body in [
            "not json",
            "{}",
            r#"{"event_id":"e1","event_type":"user_message","source_type":"im","payload":{}}"#,
            r#"{"event_id":"e1","event_type":"user_message","session_id":"s","source_type":"timer","payload":{}}"#,
        ] {
            let response = futures_lite_block_on(call(&writer(Ok(EnqueueResult::Accepted)), body));
            assert_eq!(response.status, 400, "{body}");
        }
    }

    // I1/I2：Trigger 经 Handler 接受；用户消息允许 web 来源。
    #[test]
    fn trigger_and_web_source_accepted() {
        for body in [
            r#"{"event_id":"e1","event_type":"trigger","source_type":"trigger","payload":{}}"#,
            r#"{"event_id":"e1","event_type":"user_message","session_id":"s","source_type":"web","payload":{}}"#,
        ] {
            let response = futures_lite_block_on(call(&writer(Ok(EnqueueResult::Accepted)), body));
            assert_eq!(response.status, 202, "{body}");
        }
    }

    // 极简无依赖 block_on：单线程 poll 到完成。
    fn futures_lite_block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        loop {
            match future.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(value) => return value,
                std::task::Poll::Pending => std::hint::spin_loop(),
            }
        }
    }

    // #1：解析前先拒超过 128 MiB 的 body（即便内容非法也先按超长拒绝）。
    #[test]
    fn oversized_body_rejected_before_parse() {
        let body = vec![b' '; MAX_BODY_BYTES + 1];
        let response = futures_lite_block_on(handle_enqueue(
            &writer(Ok(EnqueueResult::Accepted)),
            "agent-1",
            &body,
            "scope",
            UNIX_EPOCH,
        ));
        assert_eq!(response.status, 400);
    }

    // #8：仓内审批样例形状（call_id/actor_id 在 payload，顶层无 call_id/operator_id）端到端入队成功。
    #[test]
    fn approval_sample_end_to_end_accepted() {
        use crate::inbox::store::PgInbox;
        use crate::lakebase::fake::{FakeClock, FakeDb};
        use std::sync::Arc;
        let db = FakeDb::new();
        let clock = Arc::new(FakeClock::new(
            UNIX_EPOCH + std::time::Duration::from_secs(1_000),
        ));
        let writer = PgInbox::new(db.clone(), "tenant-a", "w-1").with_clock(clock);
        let body = r#"{"event_id":"approval-1","event_type":"approval_reply","source_type":"callback","session_id":"session-chat-01","created_at":"1970-01-01T00:16:40Z","source_metadata":{"provider":"im","channel_id":"c-1","bot_id":"b-1","conversation_id":"g-1","sender_id":"approver"},"payload":{"callback_anchor_id":"card-72","decision":"allow","call_id":"call-6","actor_id":"user-9"}}"#;
        let response = futures_lite_block_on(handle_enqueue(
            &writer,
            "agent-1",
            body.as_bytes(),
            "scope",
            UNIX_EPOCH,
        ));
        assert_eq!(response.status, 202);
        assert_eq!(db.snapshot().inbox.len(), 1);
    }
}
