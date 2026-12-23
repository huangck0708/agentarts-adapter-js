//! Outbox 纯调度逻辑：每 Agent 串行投递。
//!
//! 规则：
//! - 每 Agent 至多一条 dispatching 行（由领取语句内嵌 `NOT EXISTS dispatching` 子查询
//!   原子保证，架构师 DDL 无 one_dispatching_per_agent 索引）；存在在途行时（含结果
//!   未知改道 ledger.maybe_sent 后仍停留 dispatching 的行），整个 Agent 阻塞直到结算或核对。
//! - 严格按 outbox_id 队首领取：取 outbox_id 最小的 pending 行；仅当到期（next_retry_at
//!   为空或已过）且发送预算未耗尽时可领取。
//! - Agent 级队头阻塞：队首在退避（next_retry_at > now）时该 Agent 返回 None，
//!   后续 outbox_id 不得插队。同会话有序自然成立。
//! - 清扫：预算耗尽的 pending -> dead(retry_budget_exhausted)。
//!
//! 本期不承载紧急插队与依赖；原 ordering_key/priority/depends_on_message_id 叠加层
//! 与按目标公平轮询已移除。选取默认「严格 outbox_id 队首」。

use std::time::{Duration, SystemTime};

/// Outbox 运行参数（默认值）。
#[derive(Debug, Clone)]
pub struct OutboxParams {
    /// 投递租约时长：仅用于填充 dispatching 行的 lease_expires_at 列以满足 CHECK
    /// （架构师 DDL 要求 dispatching 时该列非空）。B9/C1：本期无过期/续租/回收语义，
    /// 该值不参与任何围栏判定。
    pub lease_ttl: Duration,
    /// 每条消息最大外部发送次数（attempt_count 只计外部发送）。
    pub max_sends: u32,
    /// 失败退避序列（第 n 次失败取第 n 项，超出钳到末项）。
    pub backoff_delays: Vec<Duration>,
    /// 主动通知限流：窗口内最大消息数。
    pub notification_limit: u32,
    /// 主动通知限流窗口。
    pub notification_window: Duration,
    /// 单次领取扫描上限（O4）：严格 outbox_id 队首 + 退避判断只需看队首若干条，
    /// 历史积压不做全量加载。
    pub claim_scan_limit: usize,
}

impl Default for OutboxParams {
    fn default() -> Self {
        Self {
            lease_ttl: Duration::from_secs(60),
            max_sends: 4,
            backoff_delays: vec![
                Duration::from_secs(10),
                Duration::from_secs(30),
                Duration::from_secs(60),
            ],
            notification_limit: 10,
            notification_window: Duration::from_secs(60),
            claim_scan_limit: 64,
        }
    }
}

impl OutboxParams {
    /// 第 attempt_count 次发送失败后的退避时长。
    pub fn backoff_delay(&self, attempt_count: u32) -> Duration {
        if self.backoff_delays.is_empty() {
            return Duration::ZERO;
        }
        let index = attempt_count.saturating_sub(1) as usize;
        self.backoff_delays[index.min(self.backoff_delays.len() - 1)]
    }
}

/// 一条非终态（pending/dispatching）消息的调度视图。
/// 字段名为调度内部词汇：attempt_count<-attempts、next_retry_at<-next_attempt_at
/// （列映射见 store::candidate_from_row）。outbox_id 为平台消息实例 ID（identity 主键）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxCandidate {
    pub outbox_id: i64,
    pub status: String,
    pub attempt_count: u32,
    pub next_retry_at: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepAction {
    Dead {
        outbox_id: i64,
        reason: &'static str,
    },
}

fn is_due(candidate: &OutboxCandidate, now: SystemTime) -> bool {
    candidate
        .next_retry_at
        .map(|retry_at| retry_at <= now)
        .unwrap_or(true)
}

/// 清扫动作：预算耗尽的 pending -> dead（仅 pending 行）。
pub fn sweep_actions(candidates: &[OutboxCandidate], params: &OutboxParams) -> Vec<SweepAction> {
    let mut actions = Vec::new();
    for candidate in candidates {
        if candidate.status != "pending" {
            continue;
        }
        if candidate.attempt_count >= params.max_sends {
            actions.push(SweepAction::Dead {
                outbox_id: candidate.outbox_id,
                reason: "retry_budget_exhausted",
            });
        }
    }
    actions
}

/// 选取下一条可领取消息的 outbox_id（每 Agent 串行，严格 outbox_id 队首）。`candidates`
/// 为该 Agent 全部非终态行。存在 dispatching 行 -> None（互斥）；否则取 outbox_id 最小的
/// pending 队首，仅当到期且预算内才返回；队首在退避则阻塞该 Agent。
pub fn select_next(
    candidates: &[OutboxCandidate],
    now: SystemTime,
    params: &OutboxParams,
) -> Option<i64> {
    // 每 Agent 单活：存在在途行（含结果未知改道 ledger 但仍 dispatching）-> 该 Agent 阻塞。
    if candidates
        .iter()
        .any(|candidate| candidate.status == "dispatching")
    {
        return None;
    }
    let head = candidates
        .iter()
        .filter(|candidate| candidate.status == "pending")
        .min_by_key(|candidate| candidate.outbox_id)?;
    if head.attempt_count >= params.max_sends {
        return None; // 清扫会将其置 dead
    }
    // Agent 级队头阻塞：退避中的队首不得被后续 outbox_id 插队。
    if is_due(head, now) {
        Some(head.outbox_id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000)
    }

    fn pending(outbox_id: i64) -> OutboxCandidate {
        OutboxCandidate {
            outbox_id,
            status: "pending".into(),
            attempt_count: 0,
            next_retry_at: None,
        }
    }

    fn backoff(mut candidate: OutboxCandidate) -> OutboxCandidate {
        candidate.next_retry_at = Some(now() + Duration::from_secs(30));
        candidate.attempt_count = 1;
        candidate
    }

    #[test]
    fn head_is_selected_in_strict_outbox_id_order() {
        let candidates = vec![pending(2), pending(1), pending(3)];
        assert_eq!(
            select_next(&candidates, now(), &OutboxParams::default()),
            Some(1)
        );
    }

    #[test]
    fn dispatching_blocks_whole_agent() {
        let mut head = pending(1);
        head.status = "dispatching".into();
        let candidates = vec![head, pending(2)];
        assert_eq!(
            select_next(&candidates, now(), &OutboxParams::default()),
            None
        );
    }

    #[test]
    fn backoff_head_blocks_agent_head_of_line() {
        // 退避中的队首 -> 整个 Agent 阻塞，后续 outbox_id 不得插队（队头阻塞）。
        let candidates = vec![backoff(pending(1)), pending(2)];
        assert_eq!(
            select_next(&candidates, now(), &OutboxParams::default()),
            None
        );
    }

    #[test]
    fn sweep_kills_budget_exhausted_only() {
        let mut exhausted = pending(1);
        exhausted.attempt_count = 4;
        let actions = sweep_actions(&[exhausted, pending(2)], &OutboxParams::default());
        assert_eq!(
            actions,
            vec![SweepAction::Dead {
                outbox_id: 1,
                reason: "retry_budget_exhausted"
            }]
        );
    }

    #[test]
    fn backoff_sequence_caps_at_last_delay() {
        let params = OutboxParams::default();
        assert_eq!(params.backoff_delay(1), Duration::from_secs(10));
        assert_eq!(params.backoff_delay(2), Duration::from_secs(30));
        assert_eq!(params.backoff_delay(3), Duration::from_secs(60));
        assert_eq!(params.backoff_delay(9), Duration::from_secs(60));
    }
}
