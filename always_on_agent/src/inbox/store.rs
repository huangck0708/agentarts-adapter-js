//! Inbox 存储实现（PostgreSQL 直连上的参数化语句）。
//!
//! - 入队：来源唯一性键编码为 `dedup_key = (source_type, id_scope, source_event_id)`
//!   （租户隐含于每租户库）；`UNIQUE(agent_id, dedup_key)` 配 `ON CONFLICT DO NOTHING`。
//!   同键重放比较 `extra_metadata.content_hash`：相等返回 Duplicate，不同返回
//!   IdempotencyConflict。对 approval_reply，「每个待决调用一个有效决策」通过读回已有
//!   approval_reply 事件载荷保证（原 approval_decisions 表已折叠移除）：相同决策返回
//!   Duplicate 不新增行，不同决策以 DecisionConflict 回滚。
//! - 领取：Agent 级单活由应用层保证（原 worker_leases 表已折叠移除）——若其他持有者
//!   有未过期 processing 租约则 claim 返回 None；事件级围栏仍依赖条件 UPDATE
//!   （status='pending'）的影响行数。lease_token 为 UUID 围栏令牌；lease_owner 为 worker_id。
//! - 结算：complete 在调用者事务内执行条件 UPDATE；租约失效返回 LeaseFenced，调用者
//!   回滚（围栏停止——不再产生副作用）。
//!
//! 实现说明：
//!   * event_id 为平台事件实例 UUID（库默认 gen_random_uuid()）；冻结的 Event.event_id
//!     仍承载来源 ID，存于 extra_metadata.source_event_id 且可恢复。
//!   * seq 由数据库序列 inbox.inbox_events_seq 分配：INSERT 省略 seq 列，列默认
//!     nextval('inbox.inbox_events_seq') 赋值并经 RETURNING seq 返回；全局唯一、同 Agent 内单调。
//!   * priority：值越小越优先——timer 类 0 / trigger 5 / approval 8 / 用户消息|@ 10。
//!   * content_hash 存于 extra_metadata.content_hash（无专列）。
//!
//! 维护进程内 lease_id → seq 映射（冻结的 Claim 签名不含 seq）；跨进程恢复不依赖此映射——
//! 过期回收仅由数据库中的租约时间戳判定。

use super::approval::{ApprovalDecision, parse_approval};
use super::content::{
    content_hash, delivery_fields, derive_id_scope, encode_fields, event_type_name,
    expected_source_type, target_key,
};
use super::json::Json;
use super::lease::{BatchCandidate, InboxParams, next_lease_id, select_batch};
use super::{Claim, EnqueueResult, Event, EventKind, InboxConsumer, InboxWriter};
use crate::lakebase::time::micros_since_epoch;
use crate::lakebase::{
    Clock, LakeBase, Row, SqlTransaction, Statement, SystemClock, Transaction, Value,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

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
            Self::LeaseFenced => f.write_str("lease expired or superseded"),
            Self::CommitUnknown => f.write_str("commit outcome unknown"),
            Self::NotFound => f.write_str("event not found"),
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

struct ClaimedLease {
    agent_id: String,
    seqs: Vec<i64>,
    /// 租约到期时刻；complete 不删除条目（提交结果未知时可重试），过期后由新 claim 淘汰。
    expires_at: SystemTime,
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
    claims: Mutex<HashMap<String, ClaimedLease>>,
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
            claims: Mutex::new(HashMap::new()),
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

    /// 仅供测试观察进程内租约表规模（验证过期条目会被淘汰，不再无界增长）。
    #[cfg(test)]
    pub(crate) fn tracked_leases(&self) -> usize {
        self.claims
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

// ---- SQL 语句（PostgreSQL 方言，$n 绑定；显式 RETURNING 列序）----
// 无 tenant_id 列；event_id 为库默认 UUID；seq 由库序列默认值分配；lease_token 为 uuid
// （以 text 参数传入并 ::uuid 转换）；content_hash/source_event_id 存于 extra_metadata。

const INSERT_EVENT: &str = "INSERT INTO inbox.inbox_events \
(agent_id, event_type, session_id, source_type, source_metadata, dedup_key, \
payload, priority, max_attempts, available_at, created_at, updated_at, extra_metadata) \
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11,$12) \
ON CONFLICT (agent_id, dedup_key) DO NOTHING \
RETURNING seq";

const SELECT_BY_KEY: &str =
    "SELECT seq, extra_metadata FROM inbox.inbox_events WHERE agent_id=$1 AND dedup_key=$2";

/// 审批冲突读回：按 (agent, session, call_id) 取最早 approval_reply 事件的载荷。
const SELECT_APPROVAL_DECISION: &str = "SELECT payload FROM inbox.inbox_events \
WHERE agent_id=$1 AND event_type='approval_reply' AND session_id=$2 \
AND payload->>'call_id'=$3 ORDER BY seq LIMIT 1";

/// Agent 级单活（应用层）：是否存在任何未过期的 processing 租约？不看持有者——
/// 同一 worker 的重复 claim 也必须被阻塞，否则进程内会同时持有两份租约。
const SELECT_ACTIVE_LEASE: &str = "SELECT 1 FROM inbox.inbox_events \
WHERE agent_id=$1 AND status='processing' AND lease_expires_at > $2 LIMIT 1";

const SELECT_PENDING: &str = "SELECT seq, event_type, session_id, source_type, \
source_metadata, payload, created_at, extra_metadata FROM inbox.inbox_events \
WHERE agent_id=$1 AND status='pending' AND available_at <= $2 ORDER BY priority, seq LIMIT $3";

const MARK_PROCESSING: &str = "UPDATE inbox.inbox_events \
SET status='processing', lease_owner=$2, lease_token=$3::uuid, lease_expires_at=$4, updated_at=$5 \
WHERE agent_id=$1 AND seq = ANY($6) AND status='pending'";

const COMPLETE_EVENTS: &str = "UPDATE inbox.inbox_events \
SET status='done', processed_at=$3, updated_at=$3 \
WHERE agent_id=$1 AND seq = ANY($2) \
AND status='processing' AND lease_token=$4::uuid AND lease_expires_at > $3";

const RENEW_EVENTS: &str = "UPDATE inbox.inbox_events SET lease_expires_at=$3, updated_at=$4 \
WHERE agent_id=$1 AND seq = ANY($2) \
AND status='processing' AND lease_token=$5::uuid AND lease_expires_at > $4";

const FAIL_EVENTS: &str = "UPDATE inbox.inbox_events \
SET status='failed', last_error=$3, processed_at=$4, updated_at=$4 \
WHERE agent_id=$1 AND seq = ANY($2) AND status='processing' AND lease_token=$5::uuid";

fn commit_map<E>(result: Result<(), E>) -> Result<(), InboxError<E>> {
    result.map_err(|_| InboxError::CommitUnknown)
}

fn validate_event<E>(event: &Event, params: &InboxParams) -> Result<(), InboxError<E>> {
    if event.agent_id.is_empty() || event.event_id.is_empty() {
        return Err(InboxError::InvalidEvent("empty agent_id or event_id"));
    }
    if matches!(event.kind, EventKind::Trigger) {
        return Err(InboxError::InvalidEvent("trigger events are not accepted"));
    }
    if let Some(session) = event.kind.session_id()
        && session.is_empty()
    {
        return Err(InboxError::InvalidEvent("empty session_id"));
    }
    if event.source_type != expected_source_type(&event.kind) {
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
        parse_approval(&payload, call_id)
            .map_err(|_| InboxError::InvalidEvent("invalid approval payload"))?;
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

/// 从查询行重建事件。列序与 SELECT_PENDING 一致：
/// 0=seq,1=event_type,2=session_id,3=source_type,4=source_metadata,5=payload,
/// 6=created_at,7=extra_metadata。Event.event_id 从 extra_metadata.source_event_id 恢复。
fn event_from_row<E>(agent_id: &str, row: &Row) -> Result<(i64, Event), InboxError<E>> {
    let corrupt = || InboxError::InvalidEvent("corrupt inbox row");
    let seq = row.int(0).ok_or_else(corrupt)?;
    let event_type = row.text(1).ok_or_else(corrupt)?;
    let session_id = row.text(2).map(str::to_owned);
    let source_type = row.text(3).ok_or_else(corrupt)?.to_owned();
    let source_metadata = row.json(4).ok_or_else(corrupt)?.to_vec();
    let payload = row.json(5).ok_or_else(corrupt)?.to_vec();
    let created_at = row.timestamp(6).ok_or_else(corrupt)?;
    let extra = row.json(7).ok_or_else(corrupt)?;
    let event_id = extra_str(extra, "source_event_id").ok_or_else(corrupt)?;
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
        seq,
        Event {
            agent_id: agent_id.to_owned(),
            event_id,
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
    fn claim_seqs<E>(&self, claim: &Claim) -> Result<Vec<i64>, InboxError<E>> {
        let claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
        match claims.get(&claim.lease_id) {
            Some(record) if record.agent_id == claim.agent_id => Ok(record.seqs.clone()),
            _ => Err(InboxError::LeaseFenced),
        }
    }

    async fn enqueue_inner(
        &self,
        event: Event,
        id_scope: &str,
    ) -> Result<EnqueueResult, InboxError<Db::Error>> {
        validate_event(&event, &self.params)?;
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
                Some((session_id.clone(), call_id.clone(), decision))
            }
            _ => None,
        };

        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;

        // 审批冲突读回（原 approval_decisions 表已折叠移除）：入队前按
        // (agent, session, call_id) 查已有 approval_reply 事件的决策。相同决策 ->
        // Duplicate 不新增行；不同决策 -> DecisionConflict 回滚。保持「重放不增加
        // inbox 行数」语义。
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

        // seq 由库序列 inbox_events_seq 默认值分配：INSERT 省略 seq 列，RETURNING seq。
        let inserted = tx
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
                    Value::timestamp(event.created_at),
                    Value::timestamp(event.created_at),
                    Value::json(extra),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;

        if !inserted.is_empty() {
            commit_map(tx.commit().await)?;
            Ok(EnqueueResult::Accepted)
        } else {
            // dedup_key 命中已有记录：比较语义内容。
            let existing = tx
                .query(Statement::new(
                    "inbox.select_event_by_key",
                    SELECT_BY_KEY,
                    vec![Value::text(&event.agent_id), Value::text(&dedup_key)],
                ))
                .await
                .map_err(InboxError::Storage)?;
            let _ = tx.rollback().await;
            let row = existing.first().ok_or(InboxError::NotFound)?;
            let extra = row
                .json(1)
                .ok_or(InboxError::InvalidEvent("missing extra_metadata"))?;
            let stored_hash = extra_str(extra, "content_hash")
                .ok_or(InboxError::InvalidEvent("missing content_hash"))?;
            if stored_hash == hash {
                Ok(EnqueueResult::Duplicate)
            } else {
                Err(InboxError::IdempotencyConflict)
            }
        }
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
        let now = self.clock.now();
        let expires = now + self.params.lease_ttl;
        let counter = self.lease_counter.fetch_add(1, Ordering::Relaxed);
        let lease_id = next_lease_id(&self.worker_id, micros_since_epoch(now), counter);

        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        // Agent 级单活（应用层；原 worker_leases 表已折叠移除）：若其他持有者有未过期
        // processing 租约，本次不领取。事件级围栏仍由下方条件 UPDATE 的影响行数保证。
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

        let rows = tx
            .query(Statement::new(
                "inbox.select_pending",
                SELECT_PENDING,
                vec![
                    Value::text(agent_id),
                    Value::timestamp(now),
                    Value::Int(self.params.claim_batch_limit as i32),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        let mut decoded = Vec::with_capacity(rows.len());
        let mut candidates = Vec::with_capacity(rows.len());
        for row in &rows {
            let (seq, event) = event_from_row(agent_id, row)?;
            let metadata = Json::parse(&event.source_metadata)
                .map_err(|_| InboxError::InvalidEvent("corrupt source_metadata"))?;
            let fields = delivery_fields(&metadata);
            let key = target_key(&fields);
            candidates.push(BatchCandidate {
                seq,
                mergeable: matches!(
                    event.kind,
                    EventKind::UserMessage { .. } | EventKind::Mention { .. }
                ),
                session_id: event.kind.session_id().map(str::to_owned),
                sender_id: fields.sender_id,
                target_key: key,
            });
            decoded.push((seq, event));
        }
        let seqs = select_batch(&candidates, &self.params);
        if seqs.is_empty() {
            commit_map(tx.commit().await)?;
            return Ok(None);
        }

        let affected = tx
            .execute(Statement::new(
                "inbox.mark_processing",
                MARK_PROCESSING,
                vec![
                    Value::text(agent_id),
                    Value::text(&self.worker_id),
                    Value::text(&lease_id),
                    Value::timestamp(expires),
                    Value::timestamp(now),
                    Value::BigIntArray(seqs.clone()),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != seqs.len() as u64 {
            let _ = tx.rollback().await;
            // 竞争失败说明另一个 claim 先取走了其中一条：这是常规重试，不是租约丢失。
            // 返回 None 让调用方下一轮重新读取待处理队列，避免把良性竞争当故障上报。
            return Ok(None);
        }
        commit_map(tx.commit().await)?;

        let events = decoded
            .into_iter()
            .filter(|(seq, _)| seqs.contains(seq))
            .map(|(_, event)| event)
            .collect();
        {
            let mut claims = self.claims.lock().unwrap_or_else(|e| e.into_inner());
            // 过期条目淘汰：complete 不删除（提交结果未知时允许重试），只能靠 TTL
            // 回收；不清理会让进程内租约表随长跑无界增长。
            claims.retain(|_, lease| lease.expires_at > now);
            claims.insert(
                lease_id.clone(),
                ClaimedLease {
                    agent_id: agent_id.to_owned(),
                    seqs,
                    expires_at: expires,
                },
            );
        }
        Ok(Some(Claim {
            agent_id: agent_id.to_owned(),
            lease_id,
            events,
        }))
    }

    async fn renew(&self, claim: &Claim) -> Result<(), Self::Error> {
        let seqs = self.claim_seqs(claim)?;
        let now = self.clock.now();
        let expires = now + self.params.lease_ttl;
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        // 原 worker_leases 续租已折叠移除：单活由 claim 应用层检查保证；此处仅续租
        // 事件租约。
        let affected = tx
            .execute(Statement::new(
                "inbox.renew_events",
                RENEW_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(seqs.clone()),
                    Value::timestamp(expires),
                    Value::timestamp(now),
                    Value::text(&claim.lease_id),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != seqs.len() as u64 {
            let _ = tx.rollback().await;
            return Err(InboxError::LeaseFenced);
        }
        commit_map(tx.commit().await)
    }

    async fn complete(&self, tx: &mut Self::Tx, claim: &Claim) -> Result<(), Self::Error> {
        let seqs = self.claim_seqs(claim)?;
        let now = self.clock.now();
        let affected = tx
            .execute(Statement::new(
                "inbox.complete",
                COMPLETE_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(seqs.clone()),
                    Value::timestamp(now),
                    Value::text(&claim.lease_id),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != seqs.len() as u64 {
            // 租约失效：调用者必须回滚整个事务（围栏停止）。
            return Err(InboxError::LeaseFenced);
        }
        // 此处不删进程内 claims 映射：complete 由调用者事务提交，提交结果未知
        // （CommitUnknown）时调用者须能重试。真正的围栏由库内条件 UPDATE
        // （processing + lease_token + 未过期）保证；对已提交事件重复 complete
        // 影响行数为 0 -> LeaseFenced。
        Ok(())
    }

    async fn fail(&self, claim: &Claim, reason: &str) -> Result<(), Self::Error> {
        let seqs = self.claim_seqs(claim)?;
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(InboxError::Storage)?;
        let affected = tx
            .execute(Statement::new(
                "inbox.fail_events",
                FAIL_EVENTS,
                vec![
                    Value::text(&claim.agent_id),
                    Value::BigIntArray(seqs.clone()),
                    Value::text(reason),
                    Value::timestamp(now),
                    Value::text(&claim.lease_id),
                ],
            ))
            .await
            .map_err(InboxError::Storage)?;
        if affected != seqs.len() as u64 {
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
