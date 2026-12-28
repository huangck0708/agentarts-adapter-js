//! approval_reply 载荷解析。
//!
//! 约定：approval_reply 载荷 JSON 对象必须携带与事件类型一致的 `call_id`，
//! 以及 `decision` 和操作人（`operator_id`，兼容仓内样例的 `actor_id`）；
//! 可选 `expires_at`（RFC 3339，授权有效期，入队时判定过期）。
//! 这些字段使事件可从数据库完整重建，并支持「每个待决调用一个有效决策」的唯一约束写入。

use super::json::Json;
use crate::lakebase::time::parse_rfc3339;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub decision: String,
    pub operator_id: String,
    pub expires_at: Option<SystemTime>,
}

/// 解析并校验 approval_reply 载荷；`call_id` 必须与事件类型一致。
pub fn parse_approval(payload: &Json, call_id: &str) -> Result<ApprovalDecision, &'static str> {
    let object = payload
        .as_object()
        .ok_or("approval payload must be object")?;
    let payload_call = object
        .get("call_id")
        .and_then(Json::as_str)
        .ok_or("approval payload missing call_id")?;
    if payload_call != call_id {
        return Err("approval payload call_id mismatch");
    }
    let decision = payload
        .str_field("decision")
        .filter(|value| !value.is_empty())
        .ok_or("approval payload missing decision")?
        .to_owned();
    // 兼容仓内审批样例：操作人字段 operator_id 缺省时回退取 actor_id。
    let operator_id = payload
        .str_field("operator_id")
        .or_else(|| payload.str_field("actor_id"))
        .filter(|value| !value.is_empty())
        .ok_or("approval payload missing operator_id")?
        .to_owned();
    let expires_at = match payload.str_field("expires_at") {
        Some(text) => Some(parse_rfc3339(text).ok_or("invalid expires_at")?),
        None => None,
    };
    Ok(ApprovalDecision {
        decision,
        operator_id,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_approval_payload() {
        let payload = Json::parse(
            br#"{"call_id":"c1","decision":"allow","operator_id":"alice","expires_at":"2026-12-21T10:00:00Z"}"#,
        )
        .unwrap();
        let decision = parse_approval(&payload, "c1").unwrap();
        assert_eq!(decision.decision, "allow");
        assert_eq!(decision.operator_id, "alice");
        assert!(decision.expires_at.is_some());
    }

    #[test]
    fn rejects_missing_or_mismatched_fields() {
        let mismatch =
            Json::parse(br#"{"call_id":"c2","decision":"allow","operator_id":"a"}"#).unwrap();
        assert!(parse_approval(&mismatch, "c1").is_err());
        let no_decision = Json::parse(br#"{"call_id":"c1","operator_id":"a"}"#).unwrap();
        assert!(parse_approval(&no_decision, "c1").is_err());
        let bad_expiry = Json::parse(
            br#"{"call_id":"c1","decision":"deny","operator_id":"a","expires_at":"soon"}"#,
        )
        .unwrap();
        assert!(parse_approval(&bad_expiry, "c1").is_err());
    }
}
