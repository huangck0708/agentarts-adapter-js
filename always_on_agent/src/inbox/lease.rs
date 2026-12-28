//! 领取批选择与租约参数（纯逻辑，无存储依赖）。
//!
//! 合并规则：仅合并**连续**的兼容用户消息/@ 事件——同一执行会话、同一有效用户身份
//! （sender）、同一投递目标；遇到首个不兼容候选即停止合并。approval_reply / fire
//! 事件永不合并；此类事件位于队首时自成一批。
//!
//! I4：合并组与独立事件**分别成批**——一次 claim 只领取一个合并组（或队首单个独立
//! 事件），不再把后续独立事件补进合并组同一批，避免整批 `event_id = ANY` 围栏把独立
//! 事件误绑合并组租约。独立事件在后续 claim 中各自成批领取/结算。
//!
//! 租约到期后 processing 行可被回收重领（新令牌、attempts 递增），renew 延长租约；
//! 单活靠「存在未过期 processing 行」判定，围栏靠 lease_token + 到期时刻双重校验。

/// Inbox 运行参数（默认值）。
#[derive(Debug, Clone)]
pub struct InboxParams {
    /// 单次领取的最大事件数。
    pub claim_batch_limit: usize,
    /// 连续兼容事件的最大合并数。
    pub merge_limit: usize,
    /// 失败重试的最大领取次数；达到后转 failed（保留毒消息预算）。
    pub max_attempts: u32,
    /// 单事件载荷字节上限（入站校验）。
    pub payload_limit_bytes: usize,
}

impl Default for InboxParams {
    fn default() -> Self {
        Self {
            claim_batch_limit: 32,
            merge_limit: 128,
            max_attempts: 5,
            payload_limit_bytes: 256 * 1024,
        }
    }
}

/// 参与批选择的候选（已按 priority, available_at, event_id 升序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCandidate {
    /// 平台事件实例 ID（identity 主键）。
    pub event_id: i64,
    /// 用户消息/@ 事件为 true；approval_reply / fire 为 false。
    pub mergeable: bool,
    pub session_id: Option<String>,
    /// 有效用户身份（可信投递元数据中的 sender）。
    pub sender_id: String,
    /// 投递目标索引（provider/channel/bot/conversation/thread 编码）。
    pub target_key: String,
}

fn compatible(head: &BatchCandidate, next: &BatchCandidate) -> bool {
    next.mergeable
        && head.session_id.is_some()
        && head.session_id == next.session_id
        && head.sender_id == next.sender_id
        && head.target_key == next.target_key
}

/// 从有序候选中选出待领取的 event_id 列表（保持输入顺序）。
///
/// 只返回队首合并组（连续兼容的用户消息/@）；队首为独立事件（approval/fire）时
/// 只返回该单个事件。不再把合并组之外的独立事件补进同一批（I4）。
pub fn select_batch(candidates: &[BatchCandidate], params: &InboxParams) -> Vec<i64> {
    let limit = params.claim_batch_limit.max(1);
    let Some(head) = candidates.first() else {
        return Vec::new();
    };
    let mut selected = vec![head.event_id];
    if !head.mergeable {
        // approval_reply / fire：自成一批，不与任何事件合并。
        return selected;
    }
    let merge_cap = params.merge_limit.min(limit);
    let mut index = 1;
    while index < candidates.len() && selected.len() < merge_cap {
        if !compatible(head, &candidates[index]) {
            break;
        }
        selected.push(candidates[index].event_id);
        index += 1;
    }
    selected
}

/// 生成围栏令牌（UUID v4 格式，存于 lease_token uuid 列）。由 worker 哈希、时间微秒
/// 与进程内单调计数器导出 128 位以保证唯一；lease_token 为 uuid，故输出为规范的
/// 十六进制字符串（8-4-4-4-12）。
pub fn next_lease_id(worker_id: &str, now_micros: i64, counter: u64) -> String {
    // FNV-1a 64 位哈希，把 worker 身份混入高位，避免跨 worker 同刻同计数器碰撞。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in worker_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut bytes = [0_u8; 16];
    bytes[0..8].copy_from_slice(&((now_micros as u64) ^ hash).to_be_bytes());
    bytes[8..16].copy_from_slice(&counter.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // 版本 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // 变体 10xx
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(event_id: i64, session: &str, sender: &str) -> BatchCandidate {
        BatchCandidate {
            event_id,
            mergeable: true,
            session_id: Some(session.into()),
            sender_id: sender.into(),
            target_key: "t".into(),
        }
    }

    fn fire(event_id: i64) -> BatchCandidate {
        BatchCandidate {
            event_id,
            mergeable: false,
            session_id: None,
            sender_id: String::new(),
            target_key: String::new(),
        }
    }

    #[test]
    fn consecutive_compatible_events_merge() {
        let candidates = vec![
            candidate(1, "s", "u"),
            candidate(2, "s", "u"),
            candidate(3, "s", "u"),
        ];
        assert_eq!(
            select_batch(&candidates, &InboxParams::default()),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn merge_stops_at_first_incompatible_candidate() {
        let candidates = vec![
            candidate(1, "s", "u"),
            candidate(2, "s", "u"),
            candidate(3, "other", "u"),
            candidate(4, "s", "u"),
        ];
        // I4：3 的会话不同终止合并；只返回合并组 [1,2]，独立事件 3/4 不再补进同批。
        assert_eq!(
            select_batch(&candidates, &InboxParams::default()),
            vec![1, 2]
        );
        let params = InboxParams {
            claim_batch_limit: 2,
            ..Default::default()
        };
        assert_eq!(select_batch(&candidates, &params), vec![1, 2]);
    }

    #[test]
    fn different_sender_or_target_breaks_merge() {
        let mut other_sender = candidate(2, "s", "someone-else");
        let candidates = vec![candidate(1, "s", "u"), other_sender.clone()];
        let params = InboxParams {
            claim_batch_limit: 1,
            ..Default::default()
        };
        assert_eq!(select_batch(&candidates, &params), vec![1]);
        other_sender.sender_id = "u".into();
        other_sender.target_key = "other-target".into();
        let candidates = vec![candidate(1, "s", "u"), other_sender];
        assert_eq!(select_batch(&candidates, &params), vec![1]);
    }

    #[test]
    fn approval_and_fire_never_merge() {
        let candidates = vec![fire(1), fire(2), candidate(3, "s", "u")];
        assert_eq!(select_batch(&candidates, &InboxParams::default()), vec![1]);
        let approval = BatchCandidate {
            event_id: 1,
            mergeable: false,
            session_id: Some("s".into()),
            sender_id: "u".into(),
            target_key: "t".into(),
        };
        let candidates = vec![approval, candidate(2, "s", "u")];
        assert_eq!(select_batch(&candidates, &InboxParams::default()), vec![1]);
    }

    #[test]
    fn empty_candidates_yield_empty_batch() {
        assert!(select_batch(&[], &InboxParams::default()).is_empty());
    }

    #[test]
    fn lease_ids_are_unique() {
        let a = next_lease_id("w", 100, 1);
        let b = next_lease_id("w", 100, 2);
        assert_ne!(a, b);
    }
}
