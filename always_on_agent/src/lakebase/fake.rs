//! 测试替身：按 [`Statement::name`] 语义路由的内存 LakeBase（仅测试编译）。
//!
//! 实现每个具名 Inbox/Outbox/Ledger 语句的条件语义（条件 UPDATE 的影响行数、
//! RETURNING 的显式列序、identity 主键自增）。事务采用「begin 克隆快照、commit 整体
//! 替换、rollback 丢弃」模型；`fail_next_commit` 注入一次提交失败以演练 commit-unknown，
//! `lose_next_commit_receipt` 注入一次提交已生效但回执丢失。
//! 它验证存储契约行为，而非 SQL 文本本身。
//!
//! schema 说明（架构师 DDL 基线）：inbox.event_id / outbox.outbox_id 为 BIGINT IDENTITY
//! 主键（无 seq/序列/唯一键/索引）；来源 event_id 与 content_hash 存于 extra_metadata；
//! outbox 无 stable_id（C2 不去重）、无 tenant_id、无 unknown 状态；message_id/kind/
//! receipt_ref 存于 correlation；「结果未知」改道 ledger.maybe_sent（stable_id=outbox_id
//! 字符串、outbox_id bigint）。租约语义：inbox 按未过期的 processing 行判单活并在领取前
//! 回收过期行；outbox 领取以内嵌 `NOT EXISTS dispatching` 判单活，结算与续租校验未过期。

use super::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use crate::inbox::json::Json;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// 极简无依赖 block_on：测试 future 不含真实 I/O，单线程 poll 到完成即可。
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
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

/// 把 `async_test!(name, { ... })` 展开为同步 #[test] + block_on。
#[macro_export]
macro_rules! async_test {
    ($name:ident, $body:block) => {
        #[test]
        fn $name() {
            $crate::lakebase::fake::block_on(async move $body)
        }
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeError(pub String);

impl fmt::Display for FakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 一行 inbox_events。event_id 为 BIGINT IDENTITY 主键；来源 ID 与 content_hash 存于
/// extra_metadata；dedup_key 为普通列（无唯一键，幂等靠应用层 SELECT-then-INSERT）；
/// lease_token 为 UUID 围栏令牌；lease_expires_at 为租约到期时间。
#[derive(Debug, Clone)]
pub struct InboxRow {
    pub agent_id: String,
    pub event_id: i64,
    pub dedup_key: String,
    pub event_type: String,
    pub session_id: Option<String>,
    pub source_type: String,
    pub source_metadata: Vec<u8>,
    pub payload: Vec<u8>,
    pub status: String,
    pub priority: i32,
    pub attempts: i64,
    pub max_attempts: i64,
    pub available_at: i64,
    pub lease_owner: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub processed_at: Option<i64>,
    pub extra_metadata: Vec<u8>,
}

/// 一行 outbox_messages（每 Agent 串行投递）。outbox_id 为 BIGINT IDENTITY 主键；
/// C2 不去重（无 stable_id）；message_id/kind/receipt_ref 存于 correlation；
/// target_ref（text）由通道目标直接派生；remote_id 映射 provider_message_id；
/// dead_reason 并入 last_error；无 tenant_id、无 unknown 状态；无排序叠加层。
#[derive(Debug, Clone)]
pub struct OutboxRow {
    pub outbox_id: i64,
    pub agent_id: String,
    pub event_id: Option<i64>,
    pub session_id: String,
    pub target_channel: String,
    pub target_ref: Option<String>,
    pub correlation: Vec<u8>,
    pub payload: Vec<u8>,
    pub status: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_attempt_at: Option<i64>,
    pub lease_owner: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub provider_message_id: Option<String>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub dispatched_at: Option<i64>,
}

/// 一行 ledger。outbox 投递副作用用 effect_type = "outbox_delivery"、
/// stable_id = outbox_id 的字符串形式（每 outbox 行唯一）；outbox_id 为 bigint 逻辑关联；
/// status 为 sending/sent/maybe_sent/failed 之一。
#[derive(Debug, Clone)]
pub struct LedgerRow {
    pub ledger_id: String,
    pub agent_id: String,
    pub effect_type: String,
    pub stable_id: String,
    pub status: String,
    pub outbox_id: Option<i64>,
    pub provider_message_id: Option<String>,
    pub attempts: i64,
    pub lease_owner: Option<String>,
    pub lease_token: Option<String>,
    pub lease_expires_at: Option<i64>,
    pub last_error: Option<String>,
    pub sent_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct FakeState {
    pub inbox: Vec<InboxRow>,
    /// Inbox IDENTITY 主键计数器（模拟 event_id GENERATED ALWAYS AS IDENTITY；全局自增）。
    pub inbox_identity: i64,
    pub outbox: Vec<OutboxRow>,
    /// Outbox IDENTITY 主键计数器（模拟 outbox_id GENERATED ALWAYS AS IDENTITY；全局自增）。
    pub outbox_identity: i64,
    pub ledger: Vec<LedgerRow>,
    /// ledger_id UUID 主键铸造计数器（真实库默认 gen_random_uuid）。
    pub uuid_seq: u64,
}

/// 由单调种子铸造确定性 UUID v4 字符串（伪造 ledger_id；真实库默认 gen_random_uuid）。
fn fake_uuid(seed: u64) -> String {
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&seed.to_be_bytes());
    bytes[8..16].copy_from_slice(&seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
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

/// jsonb 合并（correlation || patch）：patch 成员覆盖 base 中同名 key。
fn merge_json(base: &[u8], patch: &[u8]) -> Vec<u8> {
    let mut map = Json::parse(base)
        .ok()
        .and_then(|j| j.as_object().cloned())
        .unwrap_or_default();
    if let Some(patch_map) = Json::parse(patch).ok().and_then(|j| j.as_object().cloned()) {
        for (key, value) in patch_map {
            map.insert(key, value);
        }
    }
    Json::Object(map).canonical()
}

/// 内存 LakeBase。克隆共享同一状态（模拟一个租户库的多条连接）。
#[derive(Clone)]
pub struct FakeDb {
    state: Arc<Mutex<FakeState>>,
    fail_commits: Arc<AtomicUsize>,
    lose_next_commit_receipt: Arc<AtomicBool>,
}

impl Default for FakeDb {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDb {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::default())),
            fail_commits: Arc::new(AtomicUsize::new(0)),
            lose_next_commit_receipt: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 注入下一次提交失败（演练 commit-unknown）。
    pub fn fail_next_commit(&self) {
        self.fail_next_commits(1);
    }

    /// 注入接下来 `count` 次提交失败。
    pub fn fail_next_commits(&self, count: usize) {
        self.fail_commits.store(count, Ordering::SeqCst);
    }

    /// 注入一次「提交已生效但回执丢失」：状态落库后返回错误。
    pub fn lose_next_commit_receipt(&self) {
        self.lose_next_commit_receipt.store(true, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> FakeState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 会话存在性种子：session_catalog 已移除，故通知会话校验改用 inbox_events
    /// (agent, session) 存在性。此辅助推入一条最小 inbox 事件，表示「该会话有 inbox
    /// 活动」。关闭态无数据来源（session_log 状态缝缺口，O5 待决）。
    pub fn seed_session(&self, agent_id: &str, session_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.inbox_identity += 1;
        let event_id = state.inbox_identity;
        state.inbox.push(InboxRow {
            agent_id: agent_id.to_owned(),
            event_id,
            dedup_key: format!("session-seed:{session_id}"),
            event_type: "user_message".into(),
            session_id: Some(session_id.to_owned()),
            source_type: "user".into(),
            source_metadata: b"{}".to_vec(),
            payload: b"{}".to_vec(),
            status: "pending".into(),
            priority: 10,
            attempts: 0,
            max_attempts: 4,
            available_at: 0,
            lease_owner: None,
            lease_token: None,
            lease_expires_at: None,
            last_error: None,
            created_at: 0,
            updated_at: 0,
            processed_at: None,
            extra_metadata: b"{}".to_vec(),
        });
    }
}

impl LakeBase for FakeDb {
    type Error = FakeError;
    type Tx = FakeTx;

    async fn begin(&self) -> Result<Self::Tx, Self::Error> {
        let snapshot = self.state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Ok(FakeTx {
            state: snapshot,
            shared: Arc::clone(&self.state),
            fail_commits: Arc::clone(&self.fail_commits),
            lose_next_commit_receipt: Arc::clone(&self.lose_next_commit_receipt),
        })
    }
}

pub struct FakeTx {
    state: FakeState,
    shared: Arc<Mutex<FakeState>>,
    fail_commits: Arc<AtomicUsize>,
    lose_next_commit_receipt: Arc<AtomicBool>,
}

impl Transaction for FakeTx {
    type Error = FakeError;

    async fn commit(self) -> Result<(), Self::Error> {
        if self.fail_commits.load(Ordering::SeqCst) > 0 {
            self.fail_commits.fetch_sub(1, Ordering::SeqCst);
            return Err(FakeError("injected commit failure".into()));
        }
        *self.shared.lock().unwrap_or_else(|e| e.into_inner()) = self.state;
        if self.lose_next_commit_receipt.swap(false, Ordering::SeqCst) {
            return Err(FakeError("injected lost commit receipt".into()));
        }
        Ok(())
    }

    async fn rollback(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

// ---- 参数提取辅助（类型不匹配即测试失败）----

fn text(params: &[Value], index: usize) -> String {
    params[index]
        .as_text()
        .unwrap_or_else(|| panic!("param {index} not text"))
        .to_owned()
}

fn opt_text(params: &[Value], index: usize) -> Option<String> {
    if params[index].is_null() {
        None
    } else {
        Some(text(params, index))
    }
}

fn int(params: &[Value], index: usize) -> i64 {
    params[index]
        .as_int()
        .unwrap_or_else(|| panic!("param {index} not int"))
}

fn micros(params: &[Value], index: usize) -> i64 {
    match &params[index] {
        Value::TimestampMicros(value) => *value,
        other => panic!("param {index} not timestamp: {other:?}"),
    }
}

fn json_bytes(params: &[Value], index: usize) -> Vec<u8> {
    params[index]
        .as_json()
        .unwrap_or_else(|| panic!("param {index} not json"))
        .to_vec()
}

fn id_array(params: &[Value], index: usize) -> Vec<i64> {
    match &params[index] {
        Value::BigIntArray(values) => values.clone(),
        other => panic!("param {index} not bigint array: {other:?}"),
    }
}

fn opt_ts_value(micros: Option<i64>) -> Value {
    micros.map(Value::TimestampMicros).unwrap_or(Value::Null)
}

fn opt_text_value(value: &Option<String>) -> Value {
    value.as_deref().map(Value::text).unwrap_or(Value::Null)
}

fn opt_bigint_value(value: Option<i64>) -> Value {
    value.map(Value::BigInt).unwrap_or(Value::Null)
}

/// 从 approval_reply 事件载荷提取 call_id（用于审批冲突读回）。
fn payload_call_id(payload: &[u8]) -> Option<String> {
    Json::parse(payload)
        .ok()
        .and_then(|j| j.str_field("call_id").map(str::to_owned))
}

/// 从 extra_metadata 提取来源侧 event_id（用于运维列表）。
fn extra_source_event_id(extra: &[u8]) -> String {
    Json::parse(extra)
        .ok()
        .and_then(|j| j.str_field("source_event_id").map(str::to_owned))
        .unwrap_or_default()
}

impl FakeTx {
    fn inbox_rows_mut(&mut self, agent: &str, event_ids: &[i64]) -> Vec<&mut InboxRow> {
        self.state
            .inbox
            .iter_mut()
            .filter(|row| row.agent_id == agent && event_ids.contains(&row.event_id))
            .collect()
    }

    fn outbox_row_mut(&mut self, agent: &str, outbox_id: i64) -> Option<&mut OutboxRow> {
        self.state
            .outbox
            .iter_mut()
            .find(|row| row.agent_id == agent && row.outbox_id == outbox_id)
    }

    /// LEASE_MESSAGE / SELECT_BY_OUTBOX_ID_FULL 的 RETURNING 列序：
    /// outbox_id, session_id, target_channel, correlation, payload。
    fn lease_outbox_row(row: &OutboxRow) -> Row {
        Row(vec![
            Value::BigInt(row.outbox_id),
            Value::text(&row.session_id),
            Value::text(&row.target_channel),
            Value::json(row.correlation.clone()),
            Value::json(row.payload.clone()),
        ])
    }

    /// ledger upsert（唯一键 agent, effect_type='outbox_delivery', stable_id）。
    #[allow(clippy::too_many_arguments)]
    fn ledger_upsert(
        &mut self,
        agent: &str,
        stable_id: &str,
        status: &str,
        outbox_id: Option<i64>,
        provider_message_id: Option<String>,
        attempts: i64,
        last_error: Option<String>,
        sent_at: Option<i64>,
        now: i64,
    ) {
        if let Some(row) = self.state.ledger.iter_mut().find(|l| {
            l.agent_id == agent && l.effect_type == "outbox_delivery" && l.stable_id == stable_id
        }) {
            row.status = status.to_owned();
            row.outbox_id = outbox_id;
            row.provider_message_id = provider_message_id;
            row.attempts = attempts;
            row.last_error = last_error;
            row.sent_at = sent_at;
            row.updated_at = now;
            row.lease_owner = None;
            row.lease_token = None;
            row.lease_expires_at = None;
        } else {
            self.state.uuid_seq += 1;
            let ledger_id = fake_uuid(self.state.uuid_seq);
            self.state.ledger.push(LedgerRow {
                ledger_id,
                agent_id: agent.to_owned(),
                effect_type: "outbox_delivery".into(),
                stable_id: stable_id.to_owned(),
                status: status.to_owned(),
                outbox_id,
                provider_message_id,
                attempts,
                lease_owner: None,
                lease_token: None,
                lease_expires_at: None,
                last_error,
                sent_at,
                created_at: now,
                updated_at: now,
            });
        }
    }

    fn ledger_exists_maybe_sent(&self, agent: &str, outbox_id: i64) -> bool {
        self.state.ledger.iter().any(|l| {
            l.agent_id == agent
                && l.effect_type == "outbox_delivery"
                && l.outbox_id == Some(outbox_id)
                && l.status == "maybe_sent"
        })
    }

    fn dispatch(&mut self, statement: Statement) -> Result<(u64, Vec<Row>), FakeError> {
        let p = &statement.params;
        match statement.name {
            // ---- inbox（event_id IDENTITY 主键；无 seq/唯一键；幂等靠应用层先读后写）----
            "inbox.insert_event" => {
                let agent = text(p, 0);
                let event_type = text(p, 1);
                let session_id = opt_text(p, 2);
                let source_type = text(p, 3);
                let source_metadata = json_bytes(p, 4);
                let dedup_key = text(p, 5);
                let payload = json_bytes(p, 6);
                let priority = int(p, 7) as i32;
                let max_attempts = int(p, 8);
                let available_at = micros(p, 9);
                let created_at = micros(p, 10);
                let extra_metadata = json_bytes(p, 11);
                // C2/L1：无 ON CONFLICT（无唯一键）；判重由 store 先 SELECT_BY_KEY 完成。
                // event_id 由 IDENTITY 默认值分配（全局自增、同 Agent 内单调）。
                self.state.inbox_identity += 1;
                let event_id = self.state.inbox_identity;
                self.state.inbox.push(InboxRow {
                    agent_id: agent,
                    event_id,
                    dedup_key,
                    event_type,
                    session_id,
                    source_type,
                    source_metadata,
                    payload,
                    status: "pending".into(),
                    priority,
                    attempts: 0,
                    max_attempts,
                    available_at,
                    lease_owner: None,
                    lease_token: None,
                    lease_expires_at: None,
                    last_error: None,
                    created_at,
                    updated_at: created_at,
                    processed_at: None,
                    extra_metadata,
                });
                Ok((1, vec![Row(vec![Value::BigInt(event_id)])]))
            }
            "inbox.select_event_by_key" => {
                let (agent, dedup_key) = (text(p, 0), text(p, 1));
                let rows = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.dedup_key == dedup_key)
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.event_id),
                            Value::json(row.extra_metadata.clone()),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "inbox.select_approval_decision" => {
                let (agent, session, call_id) = (text(p, 0), text(p, 1), text(p, 2));
                let mut matches: Vec<&InboxRow> = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && row.event_type == "approval_reply"
                            && row.session_id.as_deref() == Some(session.as_str())
                            && payload_call_id(&row.payload).as_deref() == Some(call_id.as_str())
                    })
                    .collect();
                matches.sort_by_key(|row| row.event_id);
                let rows = matches
                    .first()
                    .map(|row| vec![Row(vec![Value::json(row.payload.clone())])])
                    .unwrap_or_default();
                Ok((0, rows))
            }
            "inbox.reclaim_expired" => {
                let (agent, now) = (text(p, 0), micros(p, 1));
                let mut affected = 0;
                for row in self.state.inbox.iter_mut() {
                    if row.agent_id == agent
                        && row.status == "processing"
                        && row.lease_expires_at.map_or(true, |expires| expires <= now)
                    {
                        // 预算耗尽者直接终结，避免回到 pending 后永远领不到。
                        if row.attempts >= row.max_attempts {
                            row.status = "failed".into();
                            row.last_error = Some("lease expired".into());
                            row.processed_at = Some(now);
                        } else {
                            row.status = "pending".into();
                        }
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.select_active_lease" => {
                // 未过期的 processing 行阻塞领取；过期行由 reclaim 先清理。
                let (agent, now) = (text(p, 0), micros(p, 1));
                let active = self.state.inbox.iter().any(|row| {
                    row.agent_id == agent
                        && row.status == "processing"
                        && row.lease_expires_at.map_or(true, |expires| expires > now)
                });
                let rows = if active {
                    vec![Row(vec![Value::BigInt(1)])]
                } else {
                    Vec::new()
                };
                Ok((0, rows))
            }
            "inbox.select_pending" => {
                let (agent, now, limit) = (text(p, 0), micros(p, 1), int(p, 2));
                let mut rows: Vec<&InboxRow> = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && row.status == "pending"
                            && row.available_at <= now
                            && row.attempts < row.max_attempts
                    })
                    .collect();
                rows.sort_by_key(|row| (row.priority, row.available_at, row.event_id));
                rows.truncate(limit.max(0) as usize);
                // I5 最小候选列：event_id, event_type, session_id, source_metadata。
                let rows = rows
                    .into_iter()
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.event_id),
                            Value::text(&row.event_type),
                            opt_text_value(&row.session_id),
                            Value::json(row.source_metadata.clone()),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "inbox.select_events_by_id" => {
                let (agent, event_ids) = (text(p, 0), id_array(p, 1));
                let mut rows: Vec<&InboxRow> = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| row.agent_id == agent && event_ids.contains(&row.event_id))
                    .collect();
                rows.sort_by_key(|row| (row.priority, row.available_at, row.event_id));
                let rows = rows
                    .into_iter()
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.event_id),
                            Value::text(&row.event_type),
                            opt_text_value(&row.session_id),
                            Value::text(&row.source_type),
                            Value::json(row.source_metadata.clone()),
                            Value::json(row.payload.clone()),
                            Value::TimestampMicros(row.created_at),
                            Value::json(row.extra_metadata.clone()),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "inbox.mark_processing" => {
                let (agent, worker, token) = (text(p, 0), text(p, 1), text(p, 2));
                let (now, event_ids, batch_size) = (micros(p, 3), id_array(p, 4), int(p, 5));
                let expires = micros(p, 6);
                // 全有或全无计数守卫：仅当选中 event_id 全部仍 pending 时整批标记。
                let pending_count = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && event_ids.contains(&row.event_id)
                            && row.status == "pending"
                            && row.attempts < row.max_attempts
                    })
                    .count() as i64;
                if pending_count != batch_size {
                    // 竞争失败：无部分标记残留。
                    return Ok((0, Vec::new()));
                }
                let mut affected = 0;
                for row in self.inbox_rows_mut(&agent, &event_ids) {
                    if row.status == "pending" && row.attempts < row.max_attempts {
                        row.status = "processing".into();
                        row.lease_owner = Some(worker.clone());
                        row.lease_token = Some(token.clone());
                        row.attempts += 1;
                        row.lease_expires_at = Some(expires);
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.complete" => {
                let (agent, event_ids) = (text(p, 0), id_array(p, 1));
                let (now, token) = (micros(p, 2), text(p, 3));
                let mut affected = 0;
                for row in self.inbox_rows_mut(&agent, &event_ids) {
                    if row.status == "processing"
                        && row.lease_token.as_deref() == Some(token.as_str())
                        && row.lease_expires_at.is_some_and(|expires| expires > now)
                    {
                        row.status = "done".into();
                        row.processed_at = Some(now);
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.fail_events" => {
                let (agent, event_ids) = (text(p, 0), id_array(p, 1));
                let (reason, now, token) = (text(p, 2), micros(p, 3), text(p, 4));
                let mut affected = 0;
                for row in self.inbox_rows_mut(&agent, &event_ids) {
                    if row.status == "processing"
                        && row.lease_token.as_deref() == Some(token.as_str())
                        && row.lease_expires_at.is_some_and(|expires| expires > now)
                    {
                        row.status = "failed".into();
                        row.last_error = Some(reason.clone());
                        row.processed_at = Some(now);
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.extend_lease" => {
                let (agent, token, expires, now) =
                    (text(p, 0), text(p, 1), micros(p, 2), micros(p, 3));
                let mut affected = 0;
                for row in self.state.inbox.iter_mut() {
                    if row.agent_id == agent
                        && row.status == "processing"
                        && row.lease_token.as_deref() == Some(token.as_str())
                        && row.lease_expires_at.is_some_and(|current| current > now)
                    {
                        row.lease_expires_at = Some(expires);
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.replay_event" => {
                let (agent, now, event_id) = (text(p, 0), micros(p, 1), int(p, 2));
                let mut affected = 0;
                for row in self.inbox_rows_mut(&agent, &[event_id]) {
                    // 次数耗尽的事件不得回到 pending（否则永远无法再被领取）。
                    if row.status == "failed" && row.attempts < row.max_attempts {
                        row.status = "pending".into();
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.processed_at = None;
                        row.updated_at = now;
                        affected += 1;
                    }
                }
                Ok((affected, Vec::new()))
            }
            "inbox.select_replay_state" => {
                let (agent, event_id) = (text(p, 0), int(p, 1));
                // 列序：status, attempts, max_attempts。
                let rows = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.event_id == event_id)
                    .map(|row| {
                        Row(vec![
                            Value::text(&row.status),
                            Value::Int(i32::try_from(row.attempts).unwrap_or(i32::MAX)),
                            Value::Int(i32::try_from(row.max_attempts).unwrap_or(i32::MAX)),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "inbox.select_settlement" => {
                let (agent, event_ids) = (text(p, 0), id_array(p, 1));
                // 列序：event_id, status, lease_token。
                let rows = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| row.agent_id == agent && event_ids.contains(&row.event_id))
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.event_id),
                            Value::text(&row.status),
                            opt_text_value(&row.lease_token),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "inbox.select_event_ids_by_lease" => {
                let (agent, token) = (text(p, 0), text(p, 1));
                // 只取当前令牌持有的 processing 事件，按 event_id 排序。
                let mut rows: Vec<&InboxRow> = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && row.status == "processing"
                            && row.lease_token.as_deref() == Some(token.as_str())
                    })
                    .collect();
                rows.sort_by_key(|row| row.event_id);
                let rows = rows
                    .into_iter()
                    .map(|row| Row(vec![Value::BigInt(row.event_id)]))
                    .collect();
                Ok((0, rows))
            }
            "inbox.list_events" => {
                let agent = text(p, 0);
                let (status, session, limit) = (opt_text(p, 1), opt_text(p, 2), int(p, 3));
                let mut rows: Vec<&InboxRow> = self
                    .state
                    .inbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && status.as_deref().map(|v| row.status == v).unwrap_or(true)
                            && session
                                .as_deref()
                                .map(|v| row.session_id.as_deref() == Some(v))
                                .unwrap_or(true)
                    })
                    .collect();
                rows.sort_by_key(|row| row.event_id);
                rows.truncate(limit.max(0) as usize);
                let rows = rows
                    .into_iter()
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.event_id),
                            Value::text(extra_source_event_id(&row.extra_metadata)),
                            Value::text(&row.event_type),
                            opt_text_value(&row.session_id),
                            Value::text(&row.status),
                            Value::BigInt(row.attempts),
                            Value::TimestampMicros(row.created_at),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            // ---- outbox（outbox_id IDENTITY 主键；C2 不去重；lease_token uuid）----
            "outbox.insert_message" => {
                let agent = text(p, 0);
                // C2：无 stable_id、无 ON CONFLICT；每次入队建新消息行。
                self.state.outbox_identity += 1;
                let outbox_id = self.state.outbox_identity;
                let now = micros(p, 8);
                self.state.outbox.push(OutboxRow {
                    outbox_id,
                    agent_id: agent,
                    event_id: None,
                    session_id: text(p, 1),
                    target_channel: text(p, 2),
                    target_ref: opt_text(p, 3),
                    correlation: json_bytes(p, 4),
                    payload: json_bytes(p, 5),
                    status: "pending".into(),
                    attempts: 0,
                    max_attempts: int(p, 6),
                    next_attempt_at: Some(micros(p, 7)),
                    lease_owner: None,
                    lease_token: None,
                    lease_expires_at: None,
                    provider_message_id: None,
                    last_error: None,
                    created_at: now,
                    updated_at: now,
                    dispatched_at: None,
                });
                Ok((1, vec![Row(vec![Value::BigInt(outbox_id)])]))
            }
            "outbox.claim_candidates" => {
                let agent = text(p, 0);
                let limit = int(p, 1).max(0) as usize;
                let mut rows: Vec<&OutboxRow> = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.status == "pending")
                    .collect();
                rows.sort_by_key(|row| row.outbox_id);
                // 列序：outbox_id, status, attempts, next_attempt_at。
                let rows = rows
                    .into_iter()
                    .take(limit)
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.outbox_id),
                            Value::text(&row.status),
                            Value::BigInt(row.attempts),
                            opt_ts_value(row.next_attempt_at),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "outbox.mark_dead_by_outbox_id" => {
                let (agent, reason, now, outbox_id) =
                    (text(p, 0), text(p, 1), micros(p, 2), int(p, 3));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row) if row.status == "pending" => {
                        row.status = "dead".into();
                        row.last_error = Some(reason);
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.lease_message" => {
                let (agent, worker, token) = (text(p, 0), text(p, 1), text(p, 2));
                let (expires, now, outbox_id) = (micros(p, 3), micros(p, 4), int(p, 5));
                // O1：内嵌 NOT EXISTS dispatching 子查询保证每 Agent 单活（无唯一索引）。
                if self
                    .state
                    .outbox
                    .iter()
                    .any(|row| row.agent_id == agent && row.status == "dispatching")
                {
                    return Ok((0, Vec::new()));
                }
                let Some(row) = self.outbox_row_mut(&agent, outbox_id) else {
                    return Ok((0, Vec::new()));
                };
                if row.status != "pending" {
                    return Ok((0, Vec::new()));
                }
                row.status = "dispatching".into();
                row.lease_owner = Some(worker);
                row.lease_token = Some(token);
                // 领取时写入租约到期时间。
                row.lease_expires_at = Some(expires);
                row.updated_at = now;
                Ok((1, vec![Self::lease_outbox_row(row)]))
            }
            "outbox.mark_delivered" => {
                let (agent, outbox_id, now, token) =
                    (text(p, 0), int(p, 1), micros(p, 2), text(p, 3));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.status = "done".into();
                        row.dispatched_at = Some(now);
                        row.updated_at = now;
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.mark_delivered_with_receipt" => {
                let (agent, outbox_id, now, token) =
                    (text(p, 0), int(p, 1), micros(p, 2), text(p, 3));
                let (provider, receipt_json) = (text(p, 4), json_bytes(p, 5));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.status = "done".into();
                        row.dispatched_at = Some(now);
                        row.updated_at = now;
                        row.provider_message_id = Some(provider);
                        row.correlation = merge_json(&row.correlation, &receipt_json);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.select_attempt" => {
                let (agent, outbox_id, token) = (text(p, 0), int(p, 1), text(p, 2));
                let rows = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && row.outbox_id == outbox_id
                            && row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                    })
                    .map(|row| Row(vec![Value::BigInt(row.attempts)]))
                    .collect();
                Ok((0, rows))
            }
            "outbox.extend_lease" => {
                let (agent, outbox_id, token) = (text(p, 0), int(p, 1), text(p, 2));
                let (expires, now) = (micros(p, 3), micros(p, 4));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|current| current > now) =>
                    {
                        row.lease_expires_at = Some(expires);
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.retry_pending" => {
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                let (retry_at, error, now, token) =
                    (micros(p, 2), text(p, 3), micros(p, 4), text(p, 5));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.status = "pending".into();
                        row.attempts += 1;
                        row.next_attempt_at = Some(retry_at);
                        row.last_error = Some(error);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.dead_from_dispatching" => {
                let (agent, outbox_id, reason, now, token) =
                    (text(p, 0), int(p, 1), text(p, 2), micros(p, 3), text(p, 4));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.status = "dead".into();
                        row.last_error = Some(reason);
                        row.attempts += 1;
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.mark_dead" => {
                let (agent, outbox_id, reason, now, token) =
                    (text(p, 0), int(p, 1), text(p, 2), micros(p, 3), text(p, 4));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.status = "dead".into();
                        row.last_error = Some(reason);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.mark_unknown" => {
                // outbox 保持 dispatching（保留租约，阻塞同一 Agent）；只记录 last_error。
                let (agent, outbox_id, reason, now, token) =
                    (text(p, 0), int(p, 1), text(p, 2), micros(p, 3), text(p, 4));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row)
                        if row.status == "dispatching"
                            && row.lease_token.as_deref() == Some(token.as_str())
                            && row.lease_expires_at.is_some_and(|expires| expires > now) =>
                    {
                        row.last_error = Some(reason);
                        row.updated_at = now;
                        1
                    }
                    _ => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.select_for_ledger" => {
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                // 列序：attempts, provider_message_id（stable_id/outbox_id 由 delivery.seq 派生）。
                let rows = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.outbox_id == outbox_id)
                    .map(|row| {
                        Row(vec![
                            Value::BigInt(row.attempts),
                            opt_text_value(&row.provider_message_id),
                        ])
                    })
                    .collect();
                Ok((0, rows))
            }
            "outbox.select_by_outbox_id_full" => {
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                let rows = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.outbox_id == outbox_id)
                    .map(Self::lease_outbox_row)
                    .collect();
                Ok((0, rows))
            }
            "outbox.select_correlation" => {
                // 扩展层投递上下文访问器（#13）：按 outbox_id 取回 correlation jsonb。
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                let rows = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.outbox_id == outbox_id)
                    .map(|row| Row(vec![Value::json(row.correlation.clone())]))
                    .collect();
                Ok((0, rows))
            }
            "outbox.select_updated_at" => {
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                let rows = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| row.agent_id == agent && row.outbox_id == outbox_id)
                    .map(|row| Row(vec![Value::TimestampMicros(row.updated_at)]))
                    .collect();
                Ok((0, rows))
            }
            "outbox.resolve_delivered" => {
                let (agent, outbox_id, now, provider) =
                    (text(p, 0), int(p, 1), micros(p, 2), text(p, 3));
                let receipt_json = json_bytes(p, 4);
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row) => {
                        row.status = "done".into();
                        row.dispatched_at = Some(now);
                        row.updated_at = now;
                        row.provider_message_id = Some(provider);
                        row.correlation = merge_json(&row.correlation, &receipt_json);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.resolve_not_sent" => {
                let (agent, outbox_id, now) = (text(p, 0), int(p, 1), micros(p, 2));
                // 真库 next_attempt_at 是 NOT NULL；Fake 显式拒绝 NULL（P0-2 回归保护）。
                if p.get(2).map(|value| value.is_null()).unwrap_or(true) {
                    return Err(FakeError(
                        "outbox.resolve_not_sent: next_attempt_at violated NOT NULL".into(),
                    ));
                }
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row) => {
                        row.status = "pending".into();
                        row.next_attempt_at = Some(now);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            "outbox.resolve_dead" => {
                let (agent, outbox_id, reason, now) =
                    (text(p, 0), int(p, 1), text(p, 2), micros(p, 3));
                let affected = match self.outbox_row_mut(&agent, outbox_id) {
                    Some(row) => {
                        row.status = "dead".into();
                        row.last_error = Some(reason);
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            // ---- ledger（effect_type='outbox_delivery'；stable_id=outbox_id 字符串）----
            "ledger.upsert_maybe_sent" => {
                let (agent, stable_id) = (text(p, 0), text(p, 1));
                let outbox_id = int(p, 2);
                let attempts = int(p, 3);
                let reason = text(p, 4);
                let now = micros(p, 5);
                self.ledger_upsert(
                    &agent,
                    &stable_id,
                    "maybe_sent",
                    Some(outbox_id),
                    None,
                    attempts,
                    Some(reason),
                    None,
                    now,
                );
                Ok((1, Vec::new()))
            }
            "ledger.upsert_sent" => {
                let (agent, stable_id) = (text(p, 0), text(p, 1));
                let outbox_id = int(p, 2);
                let provider = text(p, 3);
                let now = micros(p, 4);
                let attempts = self
                    .state
                    .ledger
                    .iter()
                    .find(|l| {
                        l.agent_id == agent
                            && l.effect_type == "outbox_delivery"
                            && l.stable_id == stable_id
                    })
                    .map(|l| l.attempts)
                    .unwrap_or(0);
                self.ledger_upsert(
                    &agent,
                    &stable_id,
                    "sent",
                    Some(outbox_id),
                    Some(provider),
                    attempts,
                    None,
                    Some(now),
                    now,
                );
                Ok((1, Vec::new()))
            }
            "ledger.resolve_sent" => {
                let (agent, provider, now, outbox_id, token) =
                    (text(p, 0), text(p, 1), micros(p, 2), int(p, 3), text(p, 4));
                let affected = match self.state.ledger.iter_mut().find(|l| {
                    l.agent_id == agent
                        && l.effect_type == "outbox_delivery"
                        && l.outbox_id == Some(outbox_id)
                        && l.status == "maybe_sent"
                        && l.lease_token.as_deref() == Some(token.as_str())
                }) {
                    Some(row) => {
                        row.status = "sent".into();
                        row.provider_message_id = Some(provider);
                        row.sent_at = Some(now);
                        row.updated_at = now;
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            "ledger.resolve_failed" => {
                let (agent, error, now, outbox_id, token) =
                    (text(p, 0), text(p, 1), micros(p, 2), int(p, 3), text(p, 4));
                let affected = match self.state.ledger.iter_mut().find(|l| {
                    l.agent_id == agent
                        && l.effect_type == "outbox_delivery"
                        && l.outbox_id == Some(outbox_id)
                        && l.status == "maybe_sent"
                        && l.lease_token.as_deref() == Some(token.as_str())
                }) {
                    Some(row) => {
                        row.status = "failed".into();
                        row.last_error = Some(error);
                        row.updated_at = now;
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            "ledger.exists_maybe_sent" => {
                let (agent, outbox_id) = (text(p, 0), int(p, 1));
                let rows = if self.ledger_exists_maybe_sent(&agent, outbox_id) {
                    vec![Row(vec![Value::BigInt(1)])]
                } else {
                    Vec::new()
                };
                Ok((0, rows))
            }
            "ledger.claim_candidates" => {
                // 只领未持租约（lease_token IS NULL）的 maybe_sent 行。仅 agent 参数。
                let agent = text(p, 0);
                let mut rows: Vec<&LedgerRow> = self
                    .state
                    .ledger
                    .iter()
                    .filter(|l| {
                        l.agent_id == agent
                            && l.effect_type == "outbox_delivery"
                            && l.status == "maybe_sent"
                            && l.lease_token.is_none()
                    })
                    .collect();
                rows.sort_by_key(|l| l.created_at);
                // 列序：ledger_id, outbox_id。
                let rows = rows
                    .first()
                    .map(|l| {
                        vec![Row(vec![
                            Value::text(&l.ledger_id),
                            opt_bigint_value(l.outbox_id),
                        ])]
                    })
                    .unwrap_or_default();
                Ok((0, rows))
            }
            "ledger.lease" => {
                let (ledger_id, worker, token, expires, now) = (
                    text(p, 0),
                    text(p, 1),
                    text(p, 2),
                    micros(p, 3),
                    micros(p, 4),
                );
                let Some(row) = self.state.ledger.iter_mut().find(|l| {
                    l.ledger_id == ledger_id && l.status == "maybe_sent" && l.lease_token.is_none()
                }) else {
                    return Ok((0, Vec::new()));
                };
                row.lease_owner = Some(worker);
                row.lease_token = Some(token);
                row.lease_expires_at = Some(expires);
                row.updated_at = now;
                // RETURNING outbox_id（bigint）。
                Ok((1, vec![Row(vec![opt_bigint_value(row.outbox_id)])]))
            }
            "ledger.release" => {
                // 释放核对租约但保留 maybe_sent（对账查询失败时供下一轮重新领取）。
                let (agent, outbox_id, now, token) =
                    (text(p, 0), int(p, 1), micros(p, 2), text(p, 3));
                let affected = match self.state.ledger.iter_mut().find(|l| {
                    l.agent_id == agent
                        && l.effect_type == "outbox_delivery"
                        && l.outbox_id == Some(outbox_id)
                        && l.status == "maybe_sent"
                        && l.lease_token.as_deref() == Some(token.as_str())
                }) {
                    Some(row) => {
                        row.lease_owner = None;
                        row.lease_token = None;
                        row.lease_expires_at = None;
                        row.updated_at = now;
                        1
                    }
                    None => 0,
                };
                Ok((affected, Vec::new()))
            }
            // ---- 通知会话存在性（inbox_events agent+session）与限流 ----
            "notification.lock_agent" => {
                // pg_advisory_xact_lock 不产生数据，仅需成功返回一行占位。
                Ok((0, vec![Row(vec![Value::Null])]))
            }
            "notification.count_recent" => {
                let (agent, since) = (text(p, 0), micros(p, 1));
                let count = self
                    .state
                    .outbox
                    .iter()
                    .filter(|row| {
                        row.agent_id == agent
                            && row.created_at > since
                            && correlation_kind(&row.correlation).as_deref() == Some("notification")
                    })
                    .count();
                Ok((0, vec![Row(vec![Value::BigInt(count as i64)])]))
            }
            "notification.session_exists" => {
                let (agent, session) = (text(p, 0), text(p, 1));
                let exists = self.state.inbox.iter().any(|row| {
                    row.agent_id == agent && row.session_id.as_deref() == Some(session.as_str())
                });
                let rows = if exists {
                    vec![Row(vec![Value::BigInt(1)])]
                } else {
                    Vec::new()
                };
                Ok((0, rows))
            }
            other => Err(FakeError(format!("unknown statement: {other}"))),
        }
    }
}

impl SqlTransaction for FakeTx {
    async fn execute(&mut self, statement: Statement) -> Result<u64, Self::Error> {
        self.dispatch(statement).map(|(affected, _)| affected)
    }

    async fn query(&mut self, statement: Statement) -> Result<Vec<Row>, Self::Error> {
        self.dispatch(statement).map(|(_, rows)| rows)
    }
}

/// 从 correlation jsonb 取 kind（仅测试替身按语义统计通知条数）。
fn correlation_kind(correlation: &[u8]) -> Option<String> {
    Json::parse(correlation)
        .ok()?
        .str_field("kind")
        .map(str::to_owned)
}

/// 测试用固定时钟。
#[derive(Debug, Clone)]
pub struct FakeClock(pub Arc<Mutex<std::time::SystemTime>>);

impl FakeClock {
    pub fn new(at: std::time::SystemTime) -> Self {
        Self(Arc::new(Mutex::new(at)))
    }

    /// 推进时钟（演练退避到期、租约/核对 TTL 等时间相关路径）。
    pub fn advance(&self, delta: std::time::Duration) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *guard += delta;
    }
}

impl super::Clock for FakeClock {
    fn now(&self) -> std::time::SystemTime {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}
