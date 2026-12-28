//! Inbox 存储实现（LakeBase 单语句幂等 SQL，决策 L1）。
//!
//! - 入队：来源唯一性键编码为 `dedup_key = (source_type, id_scope, source_event_id)`
//!   （租户隐含于每租户库）。架构师 DDL 无 `UNIQUE(agent_id, dedup_key)`，故幂等退化为
//!   **应用层 SELECT-then-INSERT**：先 `SELECT_BY_KEY` 判重，再 plain INSERT（无 ON
//!   CONFLICT）。同键重放比较 `extra_metadata.content_hash`：相等返回 Duplicate，不同
//!   返回 IdempotencyConflict。该「先读后写」非原子（无唯一键、无多语句事务），并发同键
//!   入队可能产生重复行——用户已确认接受此幂等降级（至少一次语义）。对 approval_reply，
//!   「每个待决调用一个有效决策」通过读回已有 approval_reply 事件载荷保证：相同决策返回
//!   Duplicate 不新增行，不同决策以 DecisionConflict 拒绝。
//! - 领取：Agent 级单活由「存在未过期的 processing 行」判定（`SELECT_ACTIVE_LEASE`，
//!   过期条件为 `lease_expires_at > now`）；领取前先 `RECLAIM_EXPIRED` 回收过期行；
//!   事件级围栏靠条件 UPDATE 的影响行数。`MARK_PROCESSING` 带全有或全无守卫——仅当选中
//!   的 event_id 全部仍 pending 时才整批标记，affected=0 表示竞争失败返回 None（无部分
//!   标记残留）。lease_token 为 UUID 围栏令牌；lease_owner 为 worker_id。`claim` 按合并
//!   规则成批领取，`claim_one` 只领取恰好一条。领取提交结果未知时按事件 ID 与令牌
//!   回查：已落库则恢复登记并交出 Claim，未落库则让下一轮重新领取。
//! - 结算：complete/fail 单条条件 UPDATE（status='processing' AND lease_token 匹配 AND
//!   lease_expires_at > now）；affected!=批大小返回 LeaseFenced。提交结果未知时由
//!   `settlement` 按事件 ID 与租约令牌核对库中状态。
//!
//! 实现说明：
//!   * event_id 为平台事件实例 ID（`BIGINT GENERATED ALWAYS AS IDENTITY` 主键）；冻结的
//!     Event.event_id 仍承载来源 ID，存于 extra_metadata.source_event_id 且可恢复。
//!     ClaimedEvent 同时暴露平台 event_id 与 Event。
//!   * 无 seq 列/序列：同优先级内以 identity event_id 为准（同 Agent 内单调）。
//!   * priority：值越小越优先——timer 类 0 / trigger 5 / approval 8 / 用户消息|@ 10；
//!     领取按 `priority ASC, available_at ASC, event_id ASC`。
//!   * attempts：领取时加一；仅领取 `attempts < max_attempts` 的事件。
//!   * content_hash 存于 extra_metadata.content_hash（无专列）。
//!   * 租约：领取写 `lease_expires_at = now + LEASE_TTL`；renew 按令牌延长租约；超过
//!     TTL 的 processing 行由领取前的回收语句置回 pending（预算耗尽则置 failed）。
//!
//! 进程内仅登记本进程发起过的租约（供观测/计数）；complete/fail/renew 均按库内
//! lease_token 取事件集，因此跨进程或进程重启后仍可结算。

use super::approval::{ApprovalDecision, parse_approval};
use super::content::{
    content_hash, delivery_fields, derive_id_scope, encode_fields, event_type_name,
    source_type_allowed, target_key,
};
use super::json::Json;
use super::lease::{BatchCandidate, InboxParams, next_lease_id, select_batch};
use super::{
    Claim, ClaimedEvent, EnqueueResult, Event, EventKind, InboxConsumer, InboxWriter, Settlement,
};
use crate::lakebase::time::micros_since_epoch;
use crate::lakebase::{
    Clock, LakeBase, Row, SqlTransaction, Statement, SystemClock, Transaction, Value,
};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// 处理租约时长。续租与过期回收都以它为准，避免进程崩溃后事件永久停在 processing。
const LEASE_TTL: Duration = Duration::from_secs(300);

/// Inbox 操作错误。`Storage` 包装底层 LakeBase 错误；`CommitUnknown` 表示提交结果未知
/// （调用者按来源幂等键重试，不得假定事件已入队）。
#[derive(Debug)]
pub enum InboxError<E> {
    Storage(E),
    InvalidEvent(&'static str),
    UnexpectedSession,
    IdempotencyConflict,
    DecisionConflict,
    LeaseFenced,
    CommitUnknown,
    NotFound,
    /// 领取次数已耗尽，运维重放被拒绝（事件保持 failed）。
    BudgetExhausted,
}

impl<E> From<E> for InboxError<E> {
    fn from(error: E) -> Self {
        Self::Storage(error)
    }
}

impl<E: fmt::Display> fmt::Display for InboxError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(f, "storage error: {error}"),
            Self::InvalidEvent(detail) => write!(f, "invalid event: {detail}"),
            Self::UnexpectedSession => f.write_str("fire event must not carry session_id"),
            Self::IdempotencyConflict => f.write_str("same key with different content"),
            Self::DecisionConflict => f.write_str("call already has a different decision"),
            Self::LeaseFenced => f.write_str("lease superseded or not owned"),
            Self::CommitUnknown => f.write_str("commit outcome unknown"),
            Self::NotFound => f.write_str("event not found"),
            Self::BudgetExhausted => f.write_str("retry budget exhausted"),
        }
    }
}

/// Handler 专用入队缝：显式传入可信绑定导出的来源唯一性范围。冻结的
/// [`InboxWriter::enqueue`] 使用 [`derive_id_scope`] 的默认导出。
pub trait ScopedInboxWriter {
    type Error;

    fn enqueue_scoped(
        &self,
        event: Event,
        id_scope: &str,
    ) -> impl Future<Output = Result<EnqueueResult, Self::Error>> + Send;
}

/// Inbox 的 LakeBase 存储实现。租户隔离 = 每租户一库；`tenant_id` 为进程绑定租户，
/// 仅作路由/范围标识，绝不进入 SQL（无 tenant_id 列）。
pub struct PgInbox<Db> {
    db: Db,
    tenant_id: String,
    worker_id: String,
    params: InboxParams,
    clock: Arc<dyn Clock>,
    lease_counter: AtomicU64,
    claims: Mutex<HashSet<String>>,
}

impl<Db> PgInbox<Db> {
    pub fn new(db: Db, tenant_id: impl Into<String>, worker_id: impl Into<String>) -> Self {
        Self {
            db,
            tenant_id: tenant_id.into(),
            worker_id: worker_id.into(),
            params: InboxParams::default(),
            clock: Arc::new(SystemClock),
            lease_counter: AtomicU64::new(0),
            claims: Mutex::new(HashSet::new()),
        }
    }

    pub fn with_params(mut self, params: InboxParams) -> Self {
        self.params = params;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn params(&self) -> &InboxParams {
        &self.params
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// 仅供测试观察进程内租约表规模。
    #[cfg(test)]
    pub(crate) fn tracked_leases(&self) -> usize {
        self.claims
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

// ---- SQL 语句（PostgreSQL 方言，$n 绑定；显式 RETURNING/SELECT 列序）----
// 无 tenant_id 列；event_id 为 IDENTITY 主键（INSERT 省略，RETURNING event_id）；
// lease_token 为 uuid（以 text 参数传入并 ::uuid 转换）；content_hash/source_event_id
// 存于 extra_metadata。无 seq/序列/唯一键/索引；幂等与单活靠应用层条件 SQL。

const INSERT_EVENT: &str = "INSERT INTO inbox.inbox_events \
(agent_id, event_type, session_id, source_type, source_metadata, dedup_key, \
payload, priority, max_attempts, available_at, created_at, updated_at, extra_metadata) \
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11,$12) \
RETURNING event_id";

const SELECT_BY_KEY: &str =
    "SELECT event_id, extra_metadata FROM inbox.inbox_events WHERE agent_id=$1 AND dedup_key=$2";

/// 审批冲突读回：按 (agent, session, call_id) 取最早 approval_reply 事件的载荷。
const SELECT_APPROVAL_DECISION: &str = "SELECT payload FROM inbox.inbox_events \
WHERE agent_id=$1 AND event_type='approval_reply' AND session_id=$2 \
AND payload->>'call_id'=$3 ORDER BY event_id LIMIT 1";

/// 回收过期租约：processing 且租约过期的事件回到 pending；预算耗尽者直接置 failed，
/// 避免 attempts 已到上限后再也领不到、永远停留在 processing。
const RECLAIM_EXPIRED: &str = "UPDATE inbox.inbox_events \
SET status = CASE WHEN attempts >= max_attempts THEN 'failed' ELSE 'pending' END, \
last_error = CASE WHEN attempts >= max_attempts THEN 'lease expired' ELSE last_error END, \
processed_at = CASE WHEN attempts >= max_attempts THEN $2 ELSE processed_at END, \
lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, updated_at = $2 \
WHERE agent_id=$1 AND status='processing' \
AND (lease_expires_at IS NULL OR lease_expires_at <= $2)";

/// Agent 级单活：存在未过期的 processing 行即不领取。过期行先由 `RECLAIM_EXPIRED` 清理。
const SELECT_ACTIVE_LEASE: &str = "SELECT 1 FROM inbox.inbox_events \
WHERE agent_id=$1 AND status='processing' \
AND (lease_expires_at IS NULL OR lease_expires_at > $2) LIMIT 1";

/// 待领取候选（最小列，供批选择；I5 先选后解码）。列序：
/// 0=event_id,1=event_type,2=session_id,3=source_metadata。
const SELECT_PENDING: &str = "SELECT event_id, event_type, session_id, source_metadata \
FROM inbox.inbox_events \
WHERE agent_id=$1 AND status='pending' AND available_at <= $2 AND attempts < max_attempts \
ORDER BY priority, available_at, event_id LIMIT $3";

/// 命中行全量解码（I5：仅对 select_batch 选中的 event_id 解码）。列序：
/// 0=event_id,1=event_type,2=session_id,3=source_type,4=source_metadata,5=payload,
/// 6=created_at,7=extra_metadata。
const SELECT_EVENTS_BY_ID: &str = "SELECT event_id, event_type, session_id, source_type, \
source_metadata, payload, created_at, extra_metadata FROM inbox.inbox_events \
WHERE agent_id=$1 AND event_id = ANY($2) ORDER BY priority, available_at, event_id";

/// 结算提交结果未知时的归属核对。列序：0=event_id,1=status,2=lease_token（转 text）。
const SELECT_SETTLEMENT: &str = "SELECT event_id, status, lease_token::text \
FROM inbox.inbox_events WHERE agent_id=$1 AND event_id = ANY($2)";

/// 全有或全无领取：仅当选中 event_id 全部仍 pending 且 attempts < max_attempts 时整批标记
/// （计数守卫 $6=批大小）。领取时 attempts 加一；affected=批大小→成功；affected=0→竞争
/// 失败（无部分标记残留）。领取同时写入本次租约的到期时间。
const MARK_PROCESSING: &str = "UPDATE inbox.inbox_events \
SET status='processing', lease_owner=$2, lease_token=$3::uuid, attempts=attempts+1, \
updated_at=$4, lease_expires_at=$7 \
WHERE agent_id=$1 AND event_id = ANY($5) AND status='pending' AND attempts < max_attempts \
AND (SELECT count(*) FROM inbox.inbox_events \
WHERE agent_id=$1 AND event_id = ANY($5) AND status='pending' \
AND attempts < max_attempts) = $6";

const COMPLETE_EVENTS: &str = "UPDATE inbox.inbox_events \
SET status='done', processed_at=$3, updated_at=$3 \
WHERE agent_id=$1 AND event_id = ANY($2) \
AND status='processing' AND lease_token=$4::uuid AND lease_expires_at > $3";

const FAIL_EVENTS: &str = "UPDATE inbox.inbox_events \
SET status='failed', last_error=$3, processed_at=$4, updated_at=$4 \
WHERE agent_id=$1 AND event_id = ANY($2) AND status='processing' AND lease_token=$5::uuid \
AND lease_expires_at > $4";

/// 续租：仅当前令牌持有的 processing 事件可延长，过期即视为失租。
const EXTEND_EVENTS: &str = "UPDATE inbox.inbox_events \
SET lease_expires_at=$3, updated_at=$4 \
WHERE agent_id=$1 AND lease_token=$2::uuid AND status='processing' AND lease_expires_at > $4";

/// 结算按库内令牌取事件集，不依赖进程内映射（跨进程/重启后仍可结算）。
const SELECT_EVENT_IDS_BY_LEASE: &str = "SELECT event_id FROM inbox.inbox_events \
WHERE agent_id=$1 AND lease_token=$2::uuid AND status='processing'";

fn commit_map<E>(result: Result<(), E>) -> Result<(), InboxError<E>> {
    result.map_err(|_| InboxError::CommitUnknown)
}

fn validate_event<E>(
    event: &Event,
    params: &InboxParams,
    now: SystemTime,
) -> Result<(), InboxError<E>> {
    if event.agent_id.is_empty() || event.event_id.is_empty() {
        return Err(InboxError::InvalidEvent("empty agent_id or event_id"));
    }
    if let Some(session) = event.kind.session_id() {
        if session.is_empty() {
            return Err(InboxError::InvalidEvent("empty session_id"));
        }
        // 任务会话命名空间由 Worker 派生保留；普通会话不得占用，避免执行端串用上下文。
        if super::is_task_session(session) {
            return Err(InboxError::InvalidEvent(
                "session_id uses reserved task namespace",
            ));
        }
    }
    // I1：Trigger 经 Handler 路径接受；I2：用户消息/@ 允许 im|web（集合成员判定）。
    if !source_type_allowed(&event.kind, &event.source_type) {
        return Err(InboxError::InvalidEvent("source_type mismatch"));
    }
    if event.payload.len() > params.payload_limit_bytes {
        return Err(InboxError::InvalidEvent("payload too large"));
    }
    let metadata = Json::parse(&event.source_metadata)
        .map_err(|_| InboxError::InvalidEvent("source_metadata must be JSON"))?;
    if metadata.as_object().is_none() {
        return Err(InboxError::InvalidEvent("source_metadata must be object"));
    }
    let payload = Json::parse(&event.payload)
        .map_err(|_| InboxError::InvalidEvent("payload must be JSON"))?;
    if payload.as_object().is_none() {
        return Err(InboxError::InvalidEvent("payload must be object"));
    }
    if let EventKind::ApprovalReply { call_id, .. } = &event.kind {
        if call_id.is_empty() {
            return Err(InboxError::InvalidEvent("empty call_id"));
        }
        let decision = parse_approval(&payload, call_id)
            .map_err(|_| InboxError::InvalidEvent("invalid approval payload"))?;
        // 过期授权拒绝入队：授权窗口失效后不得再批准工具调用。
        if let Some(at) = decision.expires_at
            && at <= now
        {
            return Err(InboxError::InvalidEvent("approval expired"));
        }
    }
    Ok(())
}

/// 优先级映射（值越小越优先）：timer 类 0 / trigger 5 / approval 8 / 用户消息|@ 10。
fn priority_of(kind: &EventKind) -> i32 {
    match kind {
        EventKind::ScheduleFire | EventKind::FollowUpFire => 0,
        EventKind::Trigger => 5,
        EventKind::ApprovalReply { .. } => 8,
        EventKind::UserMessage { .. } | EventKind::Mention { .. } => 10,
    }
}

/// 来源唯一性键编码（租户隐含于库）：(source_type, id_scope, source_event_id)。
fn dedup_key_of(source_type: &str, id_scope: &str, source_event_id: &str) -> String {
    encode_fields(&[Some(source_type), Some(id_scope), Some(source_event_id)])
}

/// extra_metadata：承载 content_hash（语义比较）、source_event_id（恢复冻结的
/// Event.event_id）与 id_scope（来源唯一性范围）。无专列；全部存于 extra_metadata。
fn extra_metadata_of(hash: &str, source_event_id: &str, id_scope: &str) -> Vec<u8> {
    let mut map = BTreeMap::new();
    map.insert("content_hash".to_owned(), Json::String(hash.to_owned()));
    map.insert(
        "source_event_id".to_owned(),
        Json::String(source_event_id.to_owned()),
    );
    map.insert("id_scope".to_owned(), Json::String(id_scope.to_owned()));
    Json::Object(map).canonical()
}

/// 从 extra_metadata JSON 读取字符串字段。
fn extra_str(extra: &[u8], key: &str) -> Option<String> {
    Json::parse(extra).ok()?.str_field(key).map(str::to_owned)
}

/// 从最小候选行构造批选择候选。列序与 SELECT_PENDING 一致：
/// 0=event_id,1=event_type,2=session_id,3=source_metadata。
fn candidate_from_row<E>(row: &Row) -> Result<BatchCandidate, InboxError<E>> {
    let corrupt = || InboxError::InvalidEvent("corrupt inbox row");
    let event_id = row.int(0).ok_or_else(corrupt)?;
    let event_type = row.text(1).ok_or_else(corrupt)?;
    let session_id = row.text(2).map(str::to_owned);
    let metadata_bytes = row.json(3).ok_or_else(corrupt)?;
    let metadata =
        Json::parse(metadata_bytes).map_err(|_| InboxError::InvalidEvent("corrupt metadata"))?;
    let fields = delivery_fields(&metadata);
    Ok(BatchCandidate {
        event_id,
        mergeable: matches!(event_type, "user_message" | "mention"),
        session_id,
        target_key: target_key(&fields),
        sender_id: fields.sender_id,
    })
}

/// 从查询行重建事件。列序与 SELECT_EVENTS_BY_ID 一致：
/// 0=event_id,1=event_type,2=session_id,3=source_type,4=source_metadata,5=payload,
/// 6=created_at,7=extra_metadata。Event.event_id 从 extra_metadata.source_event_id 恢复。
fn event_from_row<E>(agent_id: &str, row: &Row) -> Result<(i64, Event), InboxError<E>> {
    let corrupt = || InboxError::InvalidEvent("corrupt inbox row");
    let event_id = row.int(0).ok_or_else(corrupt)?;
    let event_type = row.text(1).ok_or_else(corrupt)?;
    let session_id = row.text(2).map(str::to_owned);
    let source_type = row.text(3).ok_or_else(corrupt)?.to_owned();
    let source_metadata = row.json(4).ok_or_else(corrupt)?.to_vec();
    let payload = row.json(5).ok_or_else(corrupt)?.to_vec();
    let created_at = row.timestamp(6).ok_or_else(corrupt)?;
    let extra = row.json(7).ok_or_else(corrupt)?;
    let source_event_id = extra_str(extra, "source_event_id").ok_or_else(corrupt)?;
    let kind = match event_type {
        "user_message" => EventKind::UserMessage {
            session_id: session_id.ok_or_else(corrupt)?,
        },
        "mention" => EventKind::Mention {
            session_id: session_id.ok_or_else(corrupt)?,
        },
        "approval_reply" => {
            let session_id = session_id.ok_or_else(corrupt)?;
            let parsed = Json::parse(&payload).map_err(|_| corrupt())?;
            let call_id = parsed.str_field("call_id").ok_or_else(corrupt)?.to_owned();
            EventKind::ApprovalReply {
                session_id,
                call_id,
            }
        }
        "trigger" => EventKind::Trigger,
        "schedule_fire" => EventKind::ScheduleFire,
        "followup_fire" => EventKind::FollowUpFire,
        _ => return Err(corrupt()),
    };
    Ok((
        event_id,
        Event {
            agent_id: agent_id.to_owned(),
            event_id: source_event_id,
            kind,
            source_type,
            source_metadata,
            created_at,
            payload,
        },
    ))
}

impl<Db> PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    async fn lease_event_ids(
        &self,
        tx: &mut Db::Tx,
        claim: &Claim,
    ) -> Result<Vec<i64>, InboxError<Db::Error>> {
        let rows = tx
            .query(Statement::new(
                "inbox.select_event_ids_by_lease",
                SELECT_EVENT_IDS_BY_LEASE,
                vec![Value::text(&claim.agent_id), Value::text(&claim.lease_id)],
            ))
            .await
            .map_err(InboxError::Storage)?;
        rows.iter()
            .map(|row| {
                row.int(0)
                    .ok_or(InboxError::InvalidEvent("corrupt inbox row"))
            })
            .collect()
    }

    /// 领取至多 `limit` 条候选事件。`limit = 1` 时不做合并，恰好领取队首一条。
    async fn claim_with_limit(
        &self,
        agent_id: &str,
        limit: usize,
    ) -> Result<Option<Claim>, InboxError<Db::Error>> {
        let now = self.clock.now();
        let expires = now.checked_add(LEASE_TTL).unwrap_or(now);
        let counter = self.lease_counter.fetch_add(1, Ordering::Relaxed);
        let lease_id = next_lease_id(&self.worker_id, micros_since_epoch(now), counter);

        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        // 先把过期租约回收，再由「存在未过期 processing 行」判断 Agent 是否在忙。
        tx.execute(Statement::new(
            "inbox.reclaim_expired",
            RECLAIM_EXPIRED,
            vec![Value::text(agent_id), Value::timestamp(now)],
        ))
        .await
        .map_err(InboxError::Storage)?;
        let active = tx
            .query(Statement::new(
                "inbox.select_active_lease",
                SELECT_ACTIVE_LEASE,
                vec![Value::text(agent_id), Value::timestamp(now)],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if !active.is_empty() {
            let _ = tx.rollback().await;
            return Ok(None);
        }

        // I5：先取最小候选列做批选择，再仅解码命中行。
        let rows = tx
            .query(Statement::new(
                "inbox.select_pending",
                SELECT_PENDING,
                vec![
                    Value::text(agent_id),
                    Value::timestamp(now),
                    Value::Int(i32::try_from(limit).unwrap_or(i32::MAX)),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in &rows {
            candidates.push(candidate_from_row(row)?);
        }
        let event_ids = select_batch(&candidates, &self.params);
        if event_ids.is_empty() {
            commit_map(tx.commit().await)?;
            return Ok(None);
        }

        // 全有或全无领取：计数守卫确保选中事件全部仍 pending 才整批标记。
        let affected = tx
            .execute(Statement::new(
                "inbox.mark_processing",
                MARK_PROCESSING,
                vec![
                    Value::text(agent_id),
                    Value::text(&self.worker_id),
                    Value::text(&lease_id),
                    Value::timestamp(now),
                    Value::BigIntArray(event_ids.clone()),
                    Value::Int(event_ids.len() as i32),
                    Value::timestamp(expires),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != event_ids.len() as u64 {
            let _ = tx.rollback().await;
            // 竞争失败：另一 claim 先取走了其中一条。返回 None 让调用方下一轮重读，
            // 避免把良性竞争当故障上报；计数守卫保证无部分标记残留。
            return Ok(None);
        }

        // 仅解码命中行（I5）。
        let hit_rows = tx
            .query(Statement::new(
                "inbox.select_events_by_id",
                SELECT_EVENTS_BY_ID,
                vec![Value::text(agent_id), Value::BigIntArray(event_ids.clone())],
            ))
            .await
            .map_err(InboxError::Storage)?;
        let mut events = Vec::with_capacity(hit_rows.len());
        for row in &hit_rows {
            let (event_id, event) = event_from_row(agent_id, row)?;
            events.push(ClaimedEvent { event_id, event });
        }
        if tx.commit().await.is_err() {
            // 提交结果未知：按事件 ID 与租约令牌回查本次标记是否已落库。
            // 已落库则恢复登记并照常交出 Claim；未落库则让下一轮重新领取。
            if !self.claim_landed(agent_id, &event_ids, &lease_id).await? {
                return Ok(None);
            }
        }

        {
            let mut claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
            claims.insert(lease_id.clone());
        }
        Ok(Some(Claim {
            agent_id: agent_id.to_owned(),
            lease_id,
            events,
        }))
    }

    /// 领取提交结果未知时回查：选中事件是否全部已置 `processing` 且令牌归本次领取。
    /// 只读核对，不产生提交副作用；回查本身失败则向调用方报存储错误。
    async fn claim_landed(
        &self,
        agent_id: &str,
        event_ids: &[i64],
        lease_id: &str,
    ) -> Result<bool, InboxError<Db::Error>> {
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        let rows = tx
            .query(Statement::new(
                "inbox.select_settlement",
                SELECT_SETTLEMENT,
                vec![
                    Value::text(agent_id),
                    Value::BigIntArray(event_ids.to_vec()),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        let _ = tx.rollback().await;
        Ok(rows.len() == event_ids.len()
            && rows
                .iter()
                .all(|row| row.text(1) == Some("processing") && row.text(2) == Some(lease_id)))
    }

    async fn enqueue_inner(
        &self,
        event: Event,
        id_scope: &str,
    ) -> Result<EnqueueResult, InboxError<Db::Error>> {
        validate_event(&event, &self.params, self.clock_now())?;
        if id_scope.is_empty() {
            return Err(InboxError::InvalidEvent("empty id_scope"));
        }
        let hash = content_hash(&event).map_err(InboxError::InvalidEvent)?;
        let event_type = event_type_name(&event.kind);
        let session_value = match event.kind.session_id() {
            Some(session) => Value::text(session),
            None => Value::Null,
        };
        let priority = priority_of(&event.kind);
        let dedup_key = dedup_key_of(&event.source_type, id_scope, &event.event_id);
        let extra = extra_metadata_of(&hash, &event.event_id, id_scope);
        let approval: Option<(String, String, ApprovalDecision)> = match &event.kind {
            EventKind::ApprovalReply {
                session_id,
                call_id,
            } => {
                let payload = Json::parse(&event.payload)
                    .map_err(|_| InboxError::InvalidEvent("payload must be JSON"))?;
                let decision = parse_approval(&payload, call_id)
                    .map_err(|_| InboxError::InvalidEvent("invalid approval payload"))?;
                if let Some(at) = decision.expires_at
                    && at <= self.clock_now()
                {
                    return Err(InboxError::InvalidEvent("approval expired"));
                }
                Some((session_id.clone(), call_id.clone(), decision))
            }
            _ => None,
        };

        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;

        // 审批冲突读回：入队前按 (agent, session, call_id) 查已有 approval_reply 决策。
        // 相同决策 -> Duplicate 不新增行；不同决策 -> DecisionConflict。
        if let Some((session_id, call_id, decision)) = &approval {
            let existing = tx
                .query(Statement::new(
                    "inbox.select_approval_decision",
                    SELECT_APPROVAL_DECISION,
                    vec![
                        Value::text(&event.agent_id),
                        Value::text(session_id),
                        Value::text(call_id),
                    ],
                ))
                .await
                .map_err(InboxError::Storage)?;
            if let Some(row) = existing.first() {
                let payload_bytes = row
                    .json(0)
                    .ok_or(InboxError::InvalidEvent("corrupt approval"))?;
                let prior = Json::parse(payload_bytes)
                    .map_err(|_| InboxError::InvalidEvent("corrupt approval"))?;
                let prior_decision = prior.str_field("decision").unwrap_or_default();
                let _ = tx.rollback().await;
                return if prior_decision == decision.decision {
                    Ok(EnqueueResult::Duplicate)
                } else {
                    Err(InboxError::DecisionConflict)
                };
            }
        }

        // 应用层幂等（无唯一键）：先 SELECT_BY_KEY 判重，比较语义内容。
        let existing = tx
            .query(Statement::new(
                "inbox.select_event_by_key",
                SELECT_BY_KEY,
                vec![Value::text(&event.agent_id), Value::text(&dedup_key)],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if let Some(row) = existing.first() {
            let extra = row
                .json(1)
                .ok_or(InboxError::InvalidEvent("missing extra_metadata"))?;
            let stored_hash = extra_str(extra, "content_hash")
                .ok_or(InboxError::InvalidEvent("missing content_hash"))?;
            let _ = tx.rollback().await;
            return if stored_hash == hash {
                Ok(EnqueueResult::Duplicate)
            } else {
                Err(InboxError::IdempotencyConflict)
            };
        }

        // event_id 由 IDENTITY 默认值分配：INSERT 省略 event_id 列，RETURNING event_id。
        // 无 ON CONFLICT（无唯一键）；先读后写非原子，并发同键可能重复（已确认降级）。
        let _inserted = tx
            .query(Statement::new(
                "inbox.insert_event",
                INSERT_EVENT,
                vec![
                    Value::text(&event.agent_id),
                    Value::text(event_type),
                    session_value,
                    Value::text(&event.source_type),
                    Value::json(event.source_metadata.clone()),
                    Value::text(&dedup_key),
                    Value::json(event.payload.clone()),
                    Value::Int(priority),
                    Value::Int(i32::try_from(self.params.max_attempts).unwrap_or(i32::MAX)),
                    // available_at = min(服务端时钟, created_at)：既保留定时/触发事件按
                    // 计划时刻（created_at）升序领取，又把调用方未来自带的 created_at 钳到
                    // 当前时钟，避免事件永久 pending。
                    Value::timestamp(self.clock_now().min(event.created_at)),
                    Value::timestamp(event.created_at),
                    Value::json(extra),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        commit_map(tx.commit().await)?;
        Ok(EnqueueResult::Accepted)
    }
}

impl<Db> ScopedInboxWriter for PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = InboxError<Db::Error>;

    async fn enqueue_scoped(
        &self,
        event: Event,
        id_scope: &str,
    ) -> Result<EnqueueResult, Self::Error> {
        self.enqueue_inner(event, id_scope).await
    }
}

impl<Db> InboxWriter for PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = InboxError<Db::Error>;

    async fn enqueue(&self, event: Event) -> Result<EnqueueResult, Self::Error> {
        let metadata = Json::parse(&event.source_metadata)
            .map_err(|_| InboxError::InvalidEvent("source_metadata must be JSON"))?;
        let id_scope = derive_id_scope(&event.source_type, &metadata);
        self.enqueue_inner(event, &id_scope).await
    }
}

impl<Db> InboxConsumer for PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = InboxError<Db::Error>;
    type Tx = Db::Tx;

    async fn claim(&self, agent_id: &str) -> Result<Option<Claim>, Self::Error> {
        self.claim_with_limit(agent_id, self.params.claim_batch_limit)
            .await
    }

    async fn claim_one(&self, agent_id: &str) -> Result<Option<Claim>, Self::Error> {
        self.claim_with_limit(agent_id, 1).await
    }

    async fn renew(&self, claim: &Claim) -> Result<(), Self::Error> {
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        let event_ids = self.lease_event_ids(&mut tx, claim).await?;
        if event_ids.is_empty() {
            let _ = tx.rollback().await;
            return Err(InboxError::LeaseFenced);
        }
        let now = self.clock.now();
        let expires = now.checked_add(LEASE_TTL).unwrap_or(now);
        let affected = tx
            .execute(Statement::new(
                "inbox.extend_lease",
                EXTEND_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::text(&claim.lease_id),
                    Value::timestamp(expires),
                    Value::timestamp(now),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        commit_map(tx.commit().await)?;
        if affected != event_ids.len() as u64 {
            return Err(InboxError::LeaseFenced);
        }
        Ok(())
    }

    async fn complete(&self, tx: &mut Self::Tx, claim: &Claim) -> Result<(), Self::Error> {
        let event_ids = self.lease_event_ids(tx, claim).await?;
        if event_ids.is_empty() {
            return Err(InboxError::LeaseFenced);
        }
        let now = self.clock.now();
        let affected = tx
            .execute(Statement::new(
                "inbox.complete",
                COMPLETE_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(event_ids.clone()),
                    Value::timestamp(now),
                    Value::text(&claim.lease_id),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != event_ids.len() as u64 {
            // 租约失效或事件已结算：调用者必须回滚整个事务；提交结果未知时用
            // `settlement` 核对库中状态后再决定是否重试。
            return Err(InboxError::LeaseFenced);
        }
        // 不删进程内 claims 映射：complete 由调用者事务提交，提交结果未知
        // （CommitUnknown）时调用者须能重试。围栏由库内条件 UPDATE（processing +
        // lease_token）保证；对已提交事件重复 complete 影响行数为 0 -> LeaseFenced。
        Ok(())
    }

    async fn fail(&self, claim: &Claim, reason: &str) -> Result<(), Self::Error> {
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        let event_ids = self.lease_event_ids(&mut tx, claim).await?;
        if event_ids.is_empty() {
            let _ = tx.rollback().await;
            return Err(InboxError::LeaseFenced);
        }
        let now = self.clock.now();
        let affected = tx
            .execute(Statement::new(
                "inbox.fail_events",
                FAIL_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(event_ids.clone()),
                    Value::text(reason),
                    Value::timestamp(now),
                    Value::text(&claim.lease_id),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != event_ids.len() as u64 {
            let _ = tx.rollback().await;
            return Err(InboxError::LeaseFenced);
        }
        commit_map(tx.commit().await)?;
        self.claims
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&claim.lease_id);
        Ok(())
    }

    async fn settlement(&self, claim: &Claim) -> Result<Settlement, Self::Error> {
        let event_ids: Vec<i64> = claim
            .events
            .iter()
            .map(|claimed| claimed.event_id)
            .collect();
        if event_ids.is_empty() {
            return Ok(Settlement::Lost);
        }
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        let rows = tx
            .query(Statement::new(
                "inbox.select_settlement",
                SELECT_SETTLEMENT,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(event_ids.clone()),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        // 只读核对：结束事务用 rollback，不产生提交副作用。
        let _ = tx.rollback().await;
        if rows.len() != event_ids.len() {
            return Ok(Settlement::Lost);
        }
        let corrupt = || InboxError::InvalidEvent("corrupt inbox row");
        let mut owned = true;
        let mut completed = true;
        for row in &rows {
            match row.text(1).ok_or_else(corrupt)? {
                "done" => owned = false,
                "processing" if row.text(2) == Some(claim.lease_id.as_str()) => completed = false,
                _ => return Ok(Settlement::Lost),
            }
        }
        Ok(if completed {
            Settlement::Completed
        } else if owned {
            Settlement::Owned
        } else {
            Settlement::Lost
        })
    }
}

/// 供 recovery/运维使用的内部访问器（同 crate）。
impl<Db> PgInbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    pub(crate) fn clock_now(&self) -> SystemTime {
        self.clock.now()
    }
}
