//! 语义比较依据（content_hash）与来源唯一性范围（id_scope）编码。
//!
//! - content_hash：对归一化业务内容做 SHA-256——事件类型、执行会话/调用、source_type、
//!   可信投递元数据与正文；排除 trace、重试序号、签名与到达时间（这些字段变化不产生
//!   新事件）。对象 key 排序后紧凑序列化，故字段顺序变化不影响哈希。
//! - id_scope：由可信绑定字段结构化编码（长度前缀，非任意字符串拼接）。IM/callback
//!   取渠道绑定/bot/会话/thread 唯一性范围；timer 类取服务注册范围。Handler 可用
//!   [`ScopedInboxWriter`] 显式传入绑定导出的范围以覆盖默认。

use super::json::Json;
use crate::inbox::{Event, EventKind};

/// 语义比较排除的顶层 key（trace / 重试序号 / 签名 / 到达时间）。
const EXCLUDED_KEYS: [&str; 8] = [
    "trace_id",
    "trace",
    "retry_seq",
    "retry_count",
    "signature",
    "received_at",
    "arrived_at",
    "arrival_time",
];

/// 可信投递字段（最小跨模块投递上下文语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryFields {
    pub provider: String,
    pub channel_id: String,
    pub bot_id: String,
    pub conversation_id: String,
    pub thread_id: Option<String>,
    pub sender_id: String,
}

/// 从 source_metadata JSON 提取可信投递字段；缺失字段为空字符串/None。
pub fn delivery_fields(metadata: &Json) -> DeliveryFields {
    let field = |key: &str| metadata.str_field(key).unwrap_or_default().to_owned();
    DeliveryFields {
        provider: field("provider"),
        channel_id: field("channel_id"),
        bot_id: field("bot_id"),
        conversation_id: field("conversation_id"),
        thread_id: metadata
            .str_field("thread_id")
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        sender_id: field("sender_id"),
    }
}

/// 结构化编码：每个字段长度前缀，缺失用显式空标记 `-`，版本前缀 `v1`。
/// 单射编码，避免任意字符串拼接导致的 key 碰撞。
pub fn encode_fields(fields: &[Option<&str>]) -> String {
    let mut out = String::from("v1");
    for field in fields {
        out.push('|');
        match field {
            Some(value) => {
                out.push_str(&value.len().to_string());
                out.push(':');
                out.push_str(value);
            }
            None => out.push('-'),
        }
    }
    out
}

/// 投递目标索引（用于排序/合并判定）：排除 sender 与执行会话。
pub fn target_key(fields: &DeliveryFields) -> String {
    encode_fields(&[
        Some(&fields.provider),
        Some(&fields.channel_id),
        Some(&fields.bot_id),
        Some(&fields.conversation_id),
        fields.thread_id.as_deref(),
    ])
}

/// 默认来源唯一性范围导出。im/callback：渠道绑定 + bot + 会话 + thread；
/// timer/followup：服务注册范围（触发类型已在 dedup key 的 source_type 中）。
pub fn derive_id_scope(source_type: &str, metadata: &Json) -> String {
    match source_type {
        "im" | "callback" => {
            let fields = delivery_fields(metadata);
            encode_fields(&[
                Some(&fields.provider),
                Some(&fields.channel_id),
                Some(&fields.bot_id),
                Some(&fields.conversation_id),
                fields.thread_id.as_deref(),
            ])
        }
        "timer" | "followup" => encode_fields(&[Some("service"), Some(source_type)]),
        _ => encode_fields(&[Some("unknown"), Some(source_type)]),
    }
}

/// 归一化：移除排除 key 后规范化序列化。输入必须是 JSON 对象。
fn normalized_object(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let value = Json::parse(bytes).map_err(|_| "invalid JSON")?;
    let map = value.as_object().ok_or("expected JSON object")?;
    let filtered = Json::Object(
        map.iter()
            .filter(|(key, _)| !EXCLUDED_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    Ok(filtered.canonical())
}

/// 计算语义比较依据（十六进制 SHA-256）。
pub fn content_hash(event: &Event) -> Result<String, &'static str> {
    let metadata = normalized_object(&event.source_metadata)?;
    let payload = normalized_object(&event.payload)?;
    let mut canonical = Vec::new();
    canonical.extend_from_slice(b"{\"event_type\":");
    super::json::write_json_string(&mut canonical, event_type_name(&event.kind));
    canonical.extend_from_slice(b",\"session_id\":");
    match event.kind.session_id() {
        Some(session) => super::json::write_json_string(&mut canonical, session),
        None => canonical.extend_from_slice(b"null"),
    }
    if let EventKind::ApprovalReply { call_id, .. } = &event.kind {
        canonical.extend_from_slice(b",\"call_id\":");
        super::json::write_json_string(&mut canonical, call_id);
    }
    canonical.extend_from_slice(b",\"source_type\":");
    super::json::write_json_string(&mut canonical, &event.source_type);
    canonical.extend_from_slice(b",\"source_metadata\":");
    canonical.extend_from_slice(&metadata);
    canonical.extend_from_slice(b",\"payload\":");
    canonical.extend_from_slice(&payload);
    canonical.push(b'}');
    Ok(hex(&sha256(&canonical)))
}

pub fn event_type_name(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::UserMessage { .. } => "user_message",
        EventKind::Mention { .. } => "mention",
        EventKind::ApprovalReply { .. } => "approval_reply",
        EventKind::Trigger => "trigger",
        EventKind::ScheduleFire => "schedule_fire",
        EventKind::FollowUpFire => "followup_fire",
    }
}

/// source_type 与事件类型的一致性（集合成员判定）。用户消息/@ 允许 im 与 web
/// 两种来源（I2）；审批回调 callback、定时 timer、跟进 followup、触发器 trigger。
pub fn allowed_source_types(kind: &EventKind) -> &'static [&'static str] {
    match kind {
        EventKind::UserMessage { .. } | EventKind::Mention { .. } => &["im", "web"],
        EventKind::ApprovalReply { .. } => &["callback"],
        EventKind::ScheduleFire => &["timer"],
        EventKind::FollowUpFire => &["followup"],
        EventKind::Trigger => &["trigger"],
    }
}

/// 校验来源类型是否属于该事件类型允许的集合。
pub fn source_type_allowed(kind: &EventKind, source_type: &str) -> bool {
    allowed_source_types(kind).contains(&source_type)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit((byte >> 4) as u32, 16).unwrap());
        out.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap());
    }
    out
}

/// SHA-256（FIPS 180-4），零依赖实现，仅用于语义比较依据。
fn sha256(message: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (message.len() as u64).wrapping_mul(8);
    let mut padded = message.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0_u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut digest = [0_u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn event(payload: &[u8], metadata: &[u8]) -> Event {
        Event {
            agent_id: "agent-1".into(),
            event_id: "im-11".into(),
            kind: EventKind::UserMessage {
                session_id: "session-chat-01".into(),
            },
            source_type: "im".into(),
            source_metadata: metadata.to_vec(),
            created_at: UNIX_EPOCH,
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn excluded_fields_and_key_order_do_not_change_hash() {
        let base = event(
            br#"{"text":"hello"}"#,
            br#"{"provider":"im","channel_id":"c","bot_id":"b","conversation_id":"g","sender_id":"u"}"#,
        );
        let reordered = event(
            br#"{"text":"hello","trace_id":"t-2","retry_seq":3,"signature":"sig"}"#,
            br#"{"sender_id":"u","conversation_id":"g","bot_id":"b","channel_id":"c","provider":"im","trace_id":"t-1"}"#,
        );
        assert_eq!(
            content_hash(&base).unwrap(),
            content_hash(&reordered).unwrap()
        );
    }

    #[test]
    fn business_content_change_changes_hash() {
        let a = event(br#"{"text":"hello"}"#, b"{}");
        let b = event(br#"{"text":"hello!"}"#, b"{}");
        assert_ne!(content_hash(&a).unwrap(), content_hash(&b).unwrap());
    }

    #[test]
    fn session_and_call_are_part_of_hash() {
        let mut a = event(br#"{"text":"x"}"#, b"{}");
        let mut b = a.clone();
        b.kind = EventKind::UserMessage {
            session_id: "other-session".into(),
        };
        assert_ne!(content_hash(&a).unwrap(), content_hash(&b).unwrap());
        a.kind = EventKind::ApprovalReply {
            session_id: "s".into(),
            call_id: "call-1".into(),
        };
        b.kind = EventKind::ApprovalReply {
            session_id: "s".into(),
            call_id: "call-2".into(),
        };
        assert_ne!(content_hash(&a).unwrap(), content_hash(&b).unwrap());
    }

    #[test]
    fn scope_encoding_is_injective_for_delimiters() {
        let a = encode_fields(&[Some("a|b"), Some("c")]);
        let b = encode_fields(&[Some("a"), Some("b|c")]);
        assert_ne!(a, b);
        let missing = encode_fields(&[Some("a"), None]);
        let empty = encode_fields(&[Some("a"), Some("")]);
        assert_ne!(missing, empty);
    }

    #[test]
    fn invalid_payload_is_rejected() {
        let bad = event(b"not json", b"{}");
        assert!(content_hash(&bad).is_err());
        let array = event(b"[1]", b"{}");
        assert!(content_hash(&array).is_err());
    }
}
