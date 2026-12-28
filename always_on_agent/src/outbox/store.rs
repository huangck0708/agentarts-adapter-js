//! Outbox 存储实现（LakeBase 单语句幂等 SQL，决策 L1）。
//!
//! - 写入（C2）：Outbox **不去重**（至少一次投递）——架构师 DDL 无 stable_id 列、无
//!   `UNIQUE(agent_id, stable_id)`，每次 enqueue 建新消息行。outbox_id 由数据库
//!   `BIGINT GENERATED ALWAYS AS IDENTITY` 主键分配：INSERT 省略 outbox_id 列并
//!   RETURNING outbox_id 读回。冻结的 `Message.message_id` 不再映射专列，存于
//!   correlation.message_id（领取时据此恢复）。Worker 事务内入队（冻结 [`OutboxWriter`]）
//!   与受控扩展入队（[`OutboxSpecWriter`]，声明 kind）。
//! - 领取（O1）：每 Agent 串行——单语句条件 UPDATE 内嵌 `NOT EXISTS dispatching` 子查询
//!   原子保证单活（架构师 DDL 无 one_dispatching_per_agent 索引）+ 严格 outbox_id 队首 +
//!   Agent 级队头阻塞（scheduler 纯函数）；领取原子性契约移交 Dispatcher（B11）。
//!   租约 = lease_owner(worker) + lease_token(uuid) + lease_expires_at；续租与结算均要求
//!   租约未过期。
//! - 结算：三态 done / pending(退避) / dead；条件 UPDATE 按 outbox_id + lease_token +
//!   lease_expires_at 未过期围栏。「已发送但结果未知」改道 ledger.maybe_sent：
//!   outbox 行保持 dispatching（阻塞同一 Agent），核对结论经
//!   [`OutboxConsumerExt::resolve_unknown`] 同时写入 ledger 与 outbox。
//!
//! 列映射：kind 无专列 -> 存于 correlation.kind；message_id -> correlation.message_id；
//! target_ref(text) 由通道目标直接派生（O2，不再由 ordering_key 计算）；correlation(jsonb)
//! = 「投递元数据 + 目标字段 + kind + message_id」合并对象，领取时据此完整重建 Target 与
//! Message；remote_id -> provider_message_id；receipt_ref -> correlation.receipt_ref；
//! dead_reason 折叠进 last_error。原排序叠加层（ordering_key/priority/depends_on_message_id）
//! 已移除；本期不承载紧急插队与依赖。
//!
//! ledger 关联键（C2）：ledger.stable_id 存 outbox_id 的字符串形式（每 outbox 行唯一 →
//! ledger 行唯一），ledger.outbox_id 为 bigint 逻辑关联；ledger 查询按 outbox_id 围栏。
//!
//! 冻结 `enqueue` 只接受 ImMessage(final) / ImCard(approval) 目标；delivery_metadata
//! 取自 payload JSON 的 `delivery_metadata` 成员，缺省时由目标字段派生（O3 统一函数）。

use super::scheduler::{OutboxCandidate, OutboxParams, SweepAction, select_next, sweep_actions};
use super::{Delivery, Message, OutboxConsumer, OutboxWriter, Target};
use crate::inbox::json::Json;
use crate::inbox::lease::next_lease_id;
use crate::lakebase::time::{micros_since_epoch, parse_rfc3339};
use crate::lakebase::{
    Clock, LakeBase, Row, SqlTransaction, Statement, SystemClock, Transaction, Value,
};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Outbox 操作错误。
#[derive(Debug)]
pub enum OutboxError<E> {
    Storage(E),
    InvalidMessage(&'static str),
    Forbidden(&'static str),
    RateLimited,
    LeaseFenced,
    CommitUnknown,
    NotFound,
    InvalidState,
}

impl<E> From<E> for OutboxError<E> {
    fn from(error: E) -> Self {
        Self::Storage(error)
    }
}

impl<E: fmt::Display> fmt::Display for OutboxError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(f, "storage error: {error}"),
            Self::InvalidMessage(detail) => write!(f, "invalid message: {detail}"),
            Self::Forbidden(detail) => write!(f, "forbidden: {detail}"),
            Self::RateLimited => f.write_str("notification rate limited"),
            Self::LeaseFenced => f.write_str("lease superseded or not owned"),
            Self::CommitUnknown => f.write_str("commit outcome unknown"),
            Self::NotFound => f.write_str("message not found"),
            Self::InvalidState => f.write_str("operation not allowed in current state"),
        }
    }
}

/// 受控扩展入队载荷：Worker / 通知服务声明业务 kind。
#[derive(Debug, Clone)]
pub struct OutboundMessage {
    pub message: Message,
    /// 业务 kind：final / approval / reminder / notification ...（存于 correlation.kind）
    pub kind: String,
    /// 可信投递元数据（JSON 对象，delivery-context）。
    pub delivery_metadata: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// `seq` 承载平台消息实例 ID（outbox_id，identity 主键）。C2 不去重，恒返回 Accepted。
    Accepted {
        seq: i64,
    },
    Duplicate,
}

/// 受控写入缝（声明 kind；本期不承载紧急插队与依赖）。
pub trait OutboxSpecWriter {
    type Error;
    type Tx: Transaction;

    fn enqueue_spec(
        &self,
        tx: &mut Self::Tx,
        spec: OutboundMessage,
    ) -> impl Future<Output = Result<EnqueueOutcome, Self::Error>> + Send;
}

/// 「已发送但结果未知」的核对结论（以 ledger 为准）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownResolution {
    Delivered {
        remote_id: String,
        receipt_ref: String,
    },
    NotSent,
    Dead {
        reason: String,
    },
}

/// 冻结 OutboxConsumer 之外的租约 / 结果未知核对生命周期缝。
///
/// 兼容假设：outbox 无 unknown 状态；「结果未知」由 ledger.maybe_sent 承载；
/// mark_unknown 保持 outbox dispatching（阻塞该 Agent），claim_unknown/resolve_unknown
/// 与 ledger 核对并据此结算 outbox。renew 按令牌延长租约。
pub trait OutboxConsumerExt {
    type Error;

    fn renew(&self, delivery: &Delivery) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn mark_unknown(
        &self,
        delivery: &Delivery,
        reason: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn claim_unknown(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<Delivery>, Self::Error>> + Send;
    fn resolve_unknown(
        &self,
        delivery: &Delivery,
        resolution: UnknownResolution,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    /// 释放本次核对租约但保留 maybe_sent（对账查询失败时供下一轮重新领取）。
    fn release_unknown(
        &self,
        delivery: &Delivery,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn mark_delivered_with_receipt(
        &self,
        delivery: &Delivery,
        remote_id: &str,
        receipt_ref: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Outbox 的 LakeBase 存储实现。租户隔离 = 每租户一库；tenant_id 字段保留用于
/// 路由 / 作用域，不再进入 SQL（库边界即租户边界）。
pub struct PgOutbox<Db> {
    db: Db,
    tenant_id: String,
    worker_id: String,
    params: OutboxParams,
    clock: Arc<dyn Clock>,
    lease_counter: AtomicU64,
}

impl<Db> PgOutbox<Db> {
    pub fn new(db: Db, tenant_id: impl Into<String>, worker_id: impl Into<String>) -> Self {
        Self {
            db,
            tenant_id: tenant_id.into(),
            worker_id: worker_id.into(),
            params: OutboxParams::default(),
            clock: Arc::new(SystemClock),
            lease_counter: AtomicU64::new(0),
        }
    }

    pub fn with_params(mut self, params: OutboxParams) -> Self {
        self.params = params;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn params(&self) -> &OutboxParams {
        &self.params
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    pub(crate) fn clock_now(&self) -> SystemTime {
        self.clock.now()
    }
}

// ---- SQL 语句（outbox_messages / ledger 列；无 tenant_id；outbox_id 为 identity 主键）----

// 单次扫描上限取自 OutboxParams.claim_scan_limit（O4）：严格 outbox_id 队首 + 退避判断
// 只需看队首若干条，历史积压不做全量加载。列序：outbox_id,status,attempts,next_attempt_at。
const CLAIM_CANDIDATES: &str = "SELECT outbox_id, status, attempts, next_attempt_at \
FROM outbox.outbox_messages \
WHERE agent_id=$1 AND status='pending' ORDER BY outbox_id LIMIT $2";

// C2 不去重：无 stable_id 列、无 ON CONFLICT；outbox_id 由 IDENTITY 默认值分配，RETURNING。
const INSERT_MESSAGE: &str = "INSERT INTO outbox.outbox_messages \
(agent_id, session_id, target_channel, target_ref, correlation, payload, \
max_attempts, next_attempt_at, created_at, updated_at) \
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9) RETURNING outbox_id";

const DEAD_BY_OUTBOX_ID: &str = "UPDATE outbox.outbox_messages SET status='dead', last_error=$2, updated_at=$3 \
WHERE agent_id=$1 AND outbox_id=$4 AND status='pending'";

// O1 单语句原子领取：内嵌 NOT EXISTS dispatching 子查询保证每 Agent 单活（无唯一索引）。
// lease_expires_at 写 now+lease_ttl；续租与结算均校验其未过期。
// RETURNING 列序：outbox_id,session_id,target_channel,correlation,payload。
const LEASE_MESSAGE: &str = "UPDATE outbox.outbox_messages \
SET status='dispatching', lease_owner=$2, lease_token=$3::uuid, lease_expires_at=$4, updated_at=$5 \
WHERE agent_id=$1 AND outbox_id=$6 AND status='pending' \
AND NOT EXISTS (SELECT 1 FROM outbox.outbox_messages WHERE agent_id=$1 AND status='dispatching') \
RETURNING outbox_id, session_id, target_channel, correlation, payload";

const MARK_DELIVERED: &str = "UPDATE outbox.outbox_messages \
SET status='done', dispatched_at=$3, updated_at=$3, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$4::uuid \
AND lease_expires_at > $3";

const MARK_DELIVERED_RECEIPT: &str = "UPDATE outbox.outbox_messages \
SET status='done', dispatched_at=$3, updated_at=$3, provider_message_id=$5, \
correlation = correlation || $6::jsonb, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$4::uuid \
AND lease_expires_at > $3";

const SELECT_ATTEMPT: &str = "SELECT attempts FROM outbox.outbox_messages \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$3::uuid";

const RETRY_PENDING: &str = "UPDATE outbox.outbox_messages \
SET status='pending', attempts=attempts+1, next_attempt_at=$3, last_error=$4, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=$5 \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$6::uuid \
AND lease_expires_at > $5";

const DEAD_FROM_DISPATCHING: &str = "UPDATE outbox.outbox_messages \
SET status='dead', last_error=$3, attempts=attempts+1, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=$4 \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$5::uuid \
AND lease_expires_at > $4";

const MARK_DEAD: &str = "UPDATE outbox.outbox_messages SET status='dead', last_error=$3, updated_at=$4, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2 \
AND status='dispatching' AND lease_token=$5::uuid AND lease_expires_at > $4";

// 扩展层投递上下文访问器（#13）：按 outbox_id 取回 correlation（含 delivery_metadata 路由）。
const SELECT_CORRELATION: &str = "SELECT correlation FROM outbox.outbox_messages \
WHERE agent_id=$1 AND outbox_id=$2";

// mark_unknown：outbox 保持 dispatching（保留租约，阻塞同一 Agent），只记录 last_error；
// attempts 只计实际发送失败，结果未知不消耗发送预算。「结果未知」由 ledger.maybe_sent 承载。
const MARK_UNKNOWN: &str = "UPDATE outbox.outbox_messages \
SET last_error=$3, updated_at=$4 \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$5::uuid \
AND lease_expires_at > $4";

/// 续租：按当前令牌延长租约；过期或令牌不符时影响 0 行，调用方停止发送。
const EXTEND_LEASE: &str = "UPDATE outbox.outbox_messages \
SET lease_expires_at=$4, updated_at=$5 \
WHERE agent_id=$1 AND outbox_id=$2 AND status='dispatching' AND lease_token=$3::uuid \
AND lease_expires_at > $5";

// 列序：attempts,provider_message_id（ledger 关联键 outbox_id 由 delivery.seq 派生）。
const SELECT_FOR_LEDGER: &str = "SELECT attempts, provider_message_id \
FROM outbox.outbox_messages WHERE agent_id=$1 AND outbox_id=$2";

// 列序：outbox_id,session_id,target_channel,correlation,payload。
const SELECT_BY_OUTBOX_ID_FULL: &str = "SELECT outbox_id, session_id, target_channel, \
correlation, payload FROM outbox.outbox_messages WHERE agent_id=$1 AND outbox_id=$2";

const RESOLVE_DELIVERED: &str = "UPDATE outbox.outbox_messages \
SET status='done', dispatched_at=$3, updated_at=$3, provider_message_id=$4, \
correlation = correlation || $5::jsonb, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2";

const RESOLVE_NOT_SENT: &str = "UPDATE outbox.outbox_messages \
SET status='pending', next_attempt_at=$3, updated_at=$3, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2";

const RESOLVE_DEAD: &str = "UPDATE outbox.outbox_messages SET status='dead', last_error=$3, updated_at=$4, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND outbox_id=$2";

// ---- ledger 语句（effect_type='outbox_delivery'；stable_id=outbox_id 字符串，outbox_id bigint）----

const LEDGER_UPSERT_MAYBE_SENT: &str = "INSERT INTO outbox.ledger \
(agent_id, effect_type, stable_id, status, outbox_id, attempts, last_error, created_at, updated_at) \
VALUES ($1,'outbox_delivery',$2,'maybe_sent',$3,$4,$5,$6,$6) \
ON CONFLICT (agent_id, effect_type, stable_id) DO UPDATE SET \
status='maybe_sent', outbox_id=EXCLUDED.outbox_id, attempts=EXCLUDED.attempts, \
last_error=EXCLUDED.last_error, updated_at=EXCLUDED.updated_at, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL";

const LEDGER_UPSERT_SENT: &str = "INSERT INTO outbox.ledger \
(agent_id, effect_type, stable_id, status, outbox_id, provider_message_id, sent_at, created_at, updated_at) \
VALUES ($1,'outbox_delivery',$2,'sent',$3,$4,$5,$5) \
ON CONFLICT (agent_id, effect_type, stable_id) DO UPDATE SET \
status='sent', outbox_id=EXCLUDED.outbox_id, provider_message_id=EXCLUDED.provider_message_id, \
sent_at=EXCLUDED.sent_at, updated_at=EXCLUDED.updated_at, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL";

const LEDGER_RESOLVE_SENT: &str = "UPDATE outbox.ledger \
SET status='sent', provider_message_id=$2, sent_at=$3, updated_at=$3, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND effect_type='outbox_delivery' AND outbox_id=$4 \
AND lease_token=$5::uuid AND status='maybe_sent'";

const LEDGER_RESOLVE_FAILED: &str = "UPDATE outbox.ledger \
SET status='failed', last_error=$2, updated_at=$3, \
lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL \
WHERE agent_id=$1 AND effect_type='outbox_delivery' AND outbox_id=$4 \
AND lease_token=$5::uuid AND status='maybe_sent'";

const LEDGER_EXISTS_MAYBE_SENT: &str = "SELECT 1 FROM outbox.ledger \
WHERE agent_id=$1 AND effect_type='outbox_delivery' AND outbox_id=$2 \
AND status='maybe_sent' LIMIT 1";

// 列序：ledger_id,outbox_id。核对只领取未持租约（lease_token IS NULL）的 maybe_sent 行。
const LEDGER_CLAIM_CANDIDATES: &str = "SELECT ledger_id, outbox_id FROM outbox.ledger \
WHERE agent_id=$1 AND effect_type='outbox_delivery' AND status='maybe_sent' \
AND lease_token IS NULL ORDER BY created_at LIMIT 1";

// RETURNING outbox_id（bigint）。lease_expires_at 仅填列（maybe_sent 无 sending CHECK 约束）。
const LEDGER_LEASE: &str = "UPDATE outbox.ledger \
SET lease_owner=$2, lease_token=$3::uuid, lease_expires_at=$4, updated_at=$5 \
WHERE ledger_id=$1::uuid AND status='maybe_sent' AND lease_token IS NULL \
RETURNING outbox_id";

// 释放核对租约但保留 maybe_sent（对账查询失败时用；按 outbox_id+lease_token 围栏）。
const LEDGER_RELEASE: &str = "UPDATE outbox.ledger \
SET lease_owner=NULL, lease_token=NULL, lease_expires_at=NULL, updated_at=$3 \
WHERE agent_id=$1 AND effect_type='outbox_delivery' AND outbox_id=$2 \
AND lease_token=$4::uuid AND status='maybe_sent'";

fn commit_map<E>(result: Result<(), E>) -> Result<(), OutboxError<E>> {
    result.map_err(|_| OutboxError::CommitUnknown)
}

fn target_channel(target: &Target) -> &'static str {
    match target {
        Target::ImMessage { .. } => "im_message",
        Target::ImCard { .. } => "im_card",
        Target::WebInject { .. } => "web_inject",
        Target::WebInbox { .. } => "web_inbox",
        Target::Push { .. } => "push",
    }
}

/// 通道目标引用（O2）：由目标的主标识字段直接派生，不再经 ordering_key 计算。
fn target_ref_of(target: &Target) -> String {
    match target {
        Target::ImMessage { thread_id } => thread_id.clone(),
        Target::ImCard { recipient, .. } => recipient.clone(),
        Target::WebInject { session_id } => session_id.clone(),
        Target::WebInbox { user_id } => user_id.clone(),
        Target::Push { recipient } => recipient.clone(),
    }
}

/// 将投递元数据 + 目标字段 + kind + message_id 合并进 correlation（存储的 jsonb 形式）。
fn correlation_object(
    target: &Target,
    metadata: &Json,
    kind: &str,
    message_id: &str,
) -> Result<Json, &'static str> {
    let mut map = metadata
        .as_object()
        .ok_or("delivery_metadata must be object")?
        .clone();
    match target {
        Target::ImMessage { thread_id } => {
            map.insert("thread_id".into(), Json::String(thread_id.clone()));
        }
        Target::ImCard { recipient, call_id } => {
            map.insert("recipient".into(), Json::String(recipient.clone()));
            map.insert("call_id".into(), Json::String(call_id.clone()));
        }
        Target::WebInject { session_id } => {
            map.insert("session_id".into(), Json::String(session_id.clone()));
        }
        Target::WebInbox { user_id } => {
            map.insert("user_id".into(), Json::String(user_id.clone()));
        }
        Target::Push { recipient } => {
            map.insert("recipient".into(), Json::String(recipient.clone()));
        }
    }
    map.insert("kind".into(), Json::String(kind.to_owned()));
    // C2：message_id 无专列，存于 correlation 供领取时恢复冻结的 Message.message_id。
    map.insert("message_id".into(), Json::String(message_id.to_owned()));
    Ok(Json::Object(map))
}

fn target_from_row(channel: &str, correlation: &Json) -> Result<Target, &'static str> {
    let field = |key: &str| -> Result<String, &'static str> {
        correlation
            .str_field(key)
            .map(str::to_owned)
            .ok_or("corrupt correlation")
    };
    match channel {
        "im_message" => Ok(Target::ImMessage {
            thread_id: field("thread_id")?,
        }),
        "im_card" => Ok(Target::ImCard {
            recipient: field("recipient")?,
            call_id: field("call_id")?,
        }),
        "web_inject" => Ok(Target::WebInject {
            session_id: field("session_id")?,
        }),
        "web_inbox" => Ok(Target::WebInbox {
            user_id: field("user_id")?,
        }),
        "push" => Ok(Target::Push {
            recipient: field("recipient")?,
        }),
        _ => Err("unknown target_channel"),
    }
}

/// im_card 必需的投递元数据字段（审批卡可被回复并校验其授权）。
fn validate_card_metadata(metadata: &Json, call_id: &str) -> Result<(), &'static str> {
    let card_call = metadata
        .str_field("call_id")
        .ok_or("im_card metadata missing call_id")?;
    if card_call != call_id {
        return Err("im_card metadata call_id mismatch");
    }
    if metadata.str_field("callback_anchor_id").is_none() {
        return Err("im_card metadata missing callback_anchor_id");
    }
    match metadata.get("authorized_approvers") {
        Some(Json::Array(items)) if !items.is_empty() => {}
        _ => return Err("im_card metadata missing authorized_approvers"),
    }
    let expires = metadata
        .str_field("expires_at")
        .ok_or("im_card metadata missing expires_at")?;
    if parse_rfc3339(expires).is_none() {
        return Err("im_card metadata invalid expires_at");
    }
    Ok(())
}

/// 审批卡过期判定：仅当 correlation 携带可解析的 `expires_at` 时才可能过期；
/// 缺失或非法视为未过期（完整校验在 enqueue 已做），避免误杀正常消息。
fn approval_card_expired(correlation: Option<&[u8]>, now: SystemTime) -> bool {
    let Some(bytes) = correlation else {
        return false;
    };
    let Ok(parsed) = Json::parse(bytes) else {
        return false;
    };
    let Some(expires) = parsed.str_field("expires_at") else {
        return false;
    };
    match parse_rfc3339(expires) {
        Some(at) => at <= now,
        None => false,
    }
}

/// 从 payload 提取 delivery_metadata 成员；缺省时由目标派生最小字段（O3 统一函数，
/// store 与 notification 共用）。ImCard 必带显式 delivery_metadata（enqueue 已校验），
/// 故无 ImCard 回退分支；仅 ImMessage 缺省时派生 provider + thread_id。
pub(crate) fn metadata_from_payload(payload: &[u8], target: &Target) -> Result<Json, &'static str> {
    let value = Json::parse(payload).map_err(|_| "payload must be JSON")?;
    if value.as_object().is_none() {
        return Err("payload must be object");
    }
    if let Some(metadata) = value.get("delivery_metadata") {
        if metadata.as_object().is_none() {
            return Err("delivery_metadata must be object");
        }
        return Ok(metadata.clone());
    }
    let mut map = std::collections::BTreeMap::new();
    map.insert("provider".to_owned(), Json::String("colink".into()));
    if let Target::ImMessage { thread_id } = target {
        map.insert("thread_id".to_owned(), Json::String(thread_id.clone()));
    }
    Ok(Json::Object(map))
}

fn validate_spec(spec: &OutboundMessage) -> Result<(), &'static str> {
    let message = &spec.message;
    if message.agent_id.is_empty() || message.session_id.is_empty() || message.message_id.is_empty()
    {
        return Err("empty agent_id/session_id/message_id");
    }
    if spec.kind.is_empty() {
        return Err("empty kind");
    }
    Ok(())
}

/// 回执回链元数据（receipt_ref 无专列，折叠进 correlation）。
fn receipt_correlation(receipt_ref: &str) -> Vec<u8> {
    let mut map = std::collections::BTreeMap::new();
    map.insert(
        "receipt_ref".to_owned(),
        Json::String(receipt_ref.to_owned()),
    );
    Json::Object(map).canonical()
}

/// 列序与 CLAIM_CANDIDATES 一致：0=outbox_id,1=status,2=attempts,3=next_attempt_at。
fn candidate_from_row<E>(row: &Row) -> Result<OutboxCandidate, OutboxError<E>> {
    let corrupt = || OutboxError::InvalidMessage("corrupt outbox row");
    Ok(OutboxCandidate {
        outbox_id: row.int(0).ok_or_else(corrupt)?,
        status: row.text(1).ok_or_else(corrupt)?.to_owned(),
        attempt_count: u32::try_from(row.int(2).ok_or_else(corrupt)?).unwrap_or(u32::MAX),
        next_retry_at: row.timestamp(3),
    })
}

/// 从 LEASE_MESSAGE / SELECT_BY_OUTBOX_ID_FULL 行重建 Delivery 消息体。
/// 列序：outbox_id, session_id, target_channel, correlation, payload。
/// Message.message_id 从 correlation.message_id 恢复（C2 无专列）。
fn message_from_lease_row<E>(agent_id: &str, row: &Row) -> Result<(i64, Message), OutboxError<E>> {
    let corrupt = || OutboxError::InvalidMessage("corrupt outbox row");
    let outbox_id = row.int(0).ok_or_else(corrupt)?;
    let session_id = row.text(1).ok_or_else(corrupt)?.to_owned();
    let channel = row.text(2).ok_or_else(corrupt)?;
    let correlation_bytes = row.json(3).ok_or_else(corrupt)?;
    let correlation = Json::parse(correlation_bytes)
        .map_err(|_| OutboxError::InvalidMessage("corrupt correlation"))?;
    let target = target_from_row(channel, &correlation).map_err(OutboxError::InvalidMessage)?;
    let message_id = correlation
        .str_field("message_id")
        .ok_or_else(corrupt)?
        .to_owned();
    let payload = row.json(4).ok_or_else(corrupt)?.to_vec();
    Ok((
        outbox_id,
        Message {
            agent_id: agent_id.to_owned(),
            session_id,
            message_id,
            target,
            payload,
        },
    ))
}

impl<Db> PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    async fn enqueue_inner(
        &self,
        tx: &mut Db::Tx,
        spec: OutboundMessage,
    ) -> Result<EnqueueOutcome, OutboxError<Db::Error>> {
        validate_spec(&spec).map_err(OutboxError::InvalidMessage)?;
        let message = &spec.message;
        let metadata = Json::parse(&spec.delivery_metadata)
            .map_err(|_| OutboxError::InvalidMessage("delivery_metadata must be JSON"))?;
        if metadata.as_object().is_none() {
            return Err(OutboxError::InvalidMessage(
                "delivery_metadata must be object",
            ));
        }
        if let Target::ImCard { call_id, .. } = &message.target {
            validate_card_metadata(&metadata, call_id).map_err(OutboxError::InvalidMessage)?;
        }
        let correlation =
            correlation_object(&message.target, &metadata, &spec.kind, &message.message_id)
                .map_err(OutboxError::InvalidMessage)?;
        let payload = Json::parse(&message.payload)
            .map_err(|_| OutboxError::InvalidMessage("payload must be JSON"))?;
        if payload.as_object().is_none() {
            return Err(OutboxError::InvalidMessage("payload must be object"));
        }
        let now = self.clock.now();

        // O2：target_ref 由通道目标直接派生（不再经 ordering_key）。
        let target_ref = target_ref_of(&message.target);
        let target_ref_value = if target_ref.is_empty() {
            Value::Null
        } else {
            Value::text(&target_ref)
        };
        // C2 不去重：outbox_id 由 IDENTITY 默认值分配，INSERT 省略 outbox_id 列，RETURNING。
        let inserted = tx
            .query(Statement::new(
                "outbox.insert_message",
                INSERT_MESSAGE,
                vec![
                    Value::text(&message.agent_id),
                    Value::text(&message.session_id),
                    Value::text(target_channel(&message.target)),
                    target_ref_value,
                    Value::json(correlation.canonical()),
                    Value::json(payload.canonical()),
                    Value::Int(i32::try_from(self.params.max_sends).unwrap_or(i32::MAX)),
                    Value::timestamp(now),
                    Value::timestamp(now),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let row = inserted
            .first()
            .ok_or(OutboxError::InvalidMessage("missing outbox_id"))?;
        let outbox_id = row
            .int(0)
            .ok_or(OutboxError::InvalidMessage("missing outbox_id"))?;
        Ok(EnqueueOutcome::Accepted { seq: outbox_id })
    }

    fn new_lease_id(&self, now: SystemTime) -> String {
        let counter = self.lease_counter.fetch_add(1, Ordering::Relaxed);
        next_lease_id(&self.worker_id, micros_since_epoch(now), counter)
    }

    async fn sweep(
        &self,
        tx: &mut Db::Tx,
        agent_id: &str,
        candidates: &[OutboxCandidate],
        now: SystemTime,
    ) -> Result<Vec<i64>, OutboxError<Db::Error>> {
        let mut dead_ids = Vec::new();
        for action in sweep_actions(candidates, &self.params) {
            let SweepAction::Dead { outbox_id, reason } = action;
            let affected = tx
                .execute(Statement::new(
                    "outbox.mark_dead_by_outbox_id",
                    DEAD_BY_OUTBOX_ID,
                    vec![
                        Value::text(agent_id),
                        Value::text(reason),
                        Value::timestamp(now),
                        Value::BigInt(outbox_id),
                    ],
                ))
                .await
                .map_err(OutboxError::Storage)?;
            // 只有真正置 dead 的行才让调用方重新扫描；0 行表示已被并发修改，
            // 重扫会自然看到最新状态，避免用未生效的 outbox_id 造成原地打转。
            if affected == 1 {
                dead_ids.push(outbox_id);
            }
        }
        Ok(dead_ids)
    }

    /// 已移交核对（ledger.maybe_sent）的投递须先经 resolve_unknown；普通结算/重试/续租拒绝。
    async fn assert_not_maybe_sent(
        &self,
        tx: &mut Db::Tx,
        agent_id: &str,
        outbox_id: i64,
    ) -> Result<(), OutboxError<Db::Error>> {
        let rows = tx
            .query(Statement::new(
                "ledger.exists_maybe_sent",
                LEDGER_EXISTS_MAYBE_SENT,
                vec![Value::text(agent_id), Value::BigInt(outbox_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if !rows.is_empty() {
            return Err(OutboxError::InvalidState);
        }
        Ok(())
    }

    /// 扩展层投递上下文访问器（#13）：按 outbox_id 取回持久化的 correlation，其中含
    /// delivery_metadata（渠道/机器人/会话）与目标字段，供连接器确定接收方。冻结的
    /// Target/Delivery 不携带这些路由字段，故由本访问器在扩展层补齐，不要求业务正文重复路由。
    pub async fn delivery_context(
        &self,
        agent_id: &str,
        outbox_id: i64,
    ) -> Result<Json, OutboxError<Db::Error>> {
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        let rows = tx
            .query(Statement::new(
                "outbox.select_correlation",
                SELECT_CORRELATION,
                vec![Value::text(agent_id), Value::BigInt(outbox_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        commit_map(tx.commit().await)?;
        let row = rows.first().ok_or(OutboxError::NotFound)?;
        let bytes = row
            .json(0)
            .ok_or(OutboxError::InvalidMessage("corrupt correlation"))?;
        Json::parse(bytes).map_err(|_| OutboxError::InvalidMessage("corrupt correlation"))
    }

    /// Upsert ledger.maybe_sent（结果未知账本；清除 ledger 租约）。stable_id=outbox_id 字符串。
    async fn ledger_mark_maybe_sent(
        &self,
        tx: &mut Db::Tx,
        agent_id: &str,
        outbox_id: i64,
        attempts: i32,
        reason: &str,
        now: SystemTime,
    ) -> Result<(), OutboxError<Db::Error>> {
        tx.execute(Statement::new(
            "ledger.upsert_maybe_sent",
            LEDGER_UPSERT_MAYBE_SENT,
            vec![
                Value::text(agent_id),
                Value::text(outbox_id.to_string()),
                Value::BigInt(outbox_id),
                Value::Int(attempts),
                Value::text(reason),
                Value::timestamp(now),
            ],
        ))
        .await
        .map_err(OutboxError::Storage)?;
        Ok(())
    }

    /// Upsert ledger.sent（回执核对账本）。stable_id=outbox_id 字符串。
    async fn ledger_mark_sent(
        &self,
        tx: &mut Db::Tx,
        agent_id: &str,
        outbox_id: i64,
        provider_message_id: &str,
        now: SystemTime,
    ) -> Result<(), OutboxError<Db::Error>> {
        tx.execute(Statement::new(
            "ledger.upsert_sent",
            LEDGER_UPSERT_SENT,
            vec![
                Value::text(agent_id),
                Value::text(outbox_id.to_string()),
                Value::BigInt(outbox_id),
                Value::text(provider_message_id),
                Value::timestamp(now),
            ],
        ))
        .await
        .map_err(OutboxError::Storage)?;
        Ok(())
    }

    /// 读取 outbox 行的 ledger 关联信息（attempts, provider_message_id）；
    /// stable_id/outbox_id 由 delivery.seq（outbox_id）派生。
    async fn select_for_ledger(
        &self,
        tx: &mut Db::Tx,
        agent_id: &str,
        outbox_id: i64,
    ) -> Result<Option<(i32, Option<String>)>, OutboxError<Db::Error>> {
        let rows = tx
            .query(Statement::new(
                "outbox.select_for_ledger",
                SELECT_FOR_LEDGER,
                vec![Value::text(agent_id), Value::BigInt(outbox_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let attempts = i32::try_from(row.int(0).unwrap_or(0)).unwrap_or(i32::MAX);
        let provider = row.text(1).map(str::to_owned);
        Ok(Some((attempts, provider)))
    }
}

impl<Db> OutboxSpecWriter for PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;
    type Tx = Db::Tx;

    async fn enqueue_spec(
        &self,
        tx: &mut Self::Tx,
        spec: OutboundMessage,
    ) -> Result<EnqueueOutcome, Self::Error> {
        self.enqueue_inner(tx, spec).await
    }
}

impl<Db> OutboxWriter for PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;
    type Tx = Db::Tx;

    async fn enqueue(&self, tx: &mut Self::Tx, message: Message) -> Result<(), Self::Error> {
        let kind = match &message.target {
            Target::ImMessage { .. } => "final",
            Target::ImCard { .. } => "approval",
            _ => {
                return Err(OutboxError::InvalidMessage(
                    "worker enqueue only accepts im_message/im_card",
                ));
            }
        };
        let metadata = metadata_from_payload(&message.payload, &message.target)
            .map_err(OutboxError::InvalidMessage)?;
        let spec = OutboundMessage {
            message,
            kind: kind.to_owned(),
            delivery_metadata: metadata.canonical(),
        };
        self.enqueue_inner(tx, spec).await.map(|_| ())
    }
}

impl<Db> OutboxConsumer for PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;

    async fn claim_next(&self, agent_id: &str) -> Result<Option<Delivery>, Self::Error> {
        let now = self.clock.now();
        // 领取时写入租约到期时间。
        let expires = now + self.params.lease_ttl;
        let scan_limit = i64::try_from(self.params.claim_scan_limit).unwrap_or(i64::MAX);
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 领取循环：清扫预算耗尽的队首、跳过过期审批卡，直到选出可发送的一条。
        // 每 Agent 单活由 LEASE_MESSAGE 内嵌 NOT EXISTS dispatching 原子保证（O1），
        // 无需独立预检；竞争失败用 Ok(None) 表达「本轮无事可做」。
        loop {
            let rows = tx
                .query(Statement::new(
                    "outbox.claim_candidates",
                    CLAIM_CANDIDATES,
                    vec![Value::text(agent_id), Value::BigInt(scan_limit)],
                ))
                .await
                .map_err(OutboxError::Storage)?;
            let candidates: Vec<OutboxCandidate> = rows
                .iter()
                .map(candidate_from_row)
                .collect::<Result<_, _>>()?;
            // 清扫置 dead 后重扫：队首与退避状态可能已变化。
            if !self
                .sweep(&mut tx, agent_id, &candidates, now)
                .await?
                .is_empty()
            {
                continue;
            }
            // 严格 outbox_id 队首 + Agent 级队头阻塞；无候选即本轮结束（含全部在退避中）。
            let Some(outbox_id) = select_next(&candidates, now, &self.params) else {
                commit_map(tx.commit().await)?;
                return Ok(None);
            };

            let lease_id = self.new_lease_id(now);
            // O1：单语句原子条件 UPDATE（NOT EXISTS dispatching + status=pending 守卫）。
            let leased = tx
                .query(Statement::new(
                    "outbox.lease_message",
                    LEASE_MESSAGE,
                    vec![
                        Value::text(agent_id),
                        Value::text(&self.worker_id),
                        Value::text(&lease_id),
                        Value::timestamp(expires),
                        Value::timestamp(now),
                        Value::BigInt(outbox_id),
                    ],
                ))
                .await
                .map_err(OutboxError::Storage)?;
            let Some(row) = leased.first() else {
                // 另一 worker 已先领取该行或已有在途行：本轮让出，下一轮重试。
                let _ = tx.rollback().await;
                return Ok(None);
            };
            if approval_card_expired(row.json(3), now) {
                // 过期审批卡停止发送并保留原因（契约 approvals 一节）。
                let affected = tx
                    .execute(Statement::new(
                        "outbox.mark_dead",
                        MARK_DEAD,
                        vec![
                            Value::text(agent_id),
                            Value::BigInt(outbox_id),
                            Value::text("approval_card_expired"),
                            Value::timestamp(now),
                            Value::text(&lease_id),
                        ],
                    ))
                    .await
                    .map_err(OutboxError::Storage)?;
                if affected != 1 {
                    let _ = tx.rollback().await;
                    return Err(OutboxError::LeaseFenced);
                }
                continue;
            }
            let (leased_id, message) = message_from_lease_row(agent_id, row)?;
            commit_map(tx.commit().await)?;
            return Ok(Some(Delivery {
                message,
                seq: leased_id as u64,
                lease_id,
            }));
        }
    }

    async fn mark_delivered(&self, delivery: &Delivery) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 已移交核对的投递不得普通完成，须经 resolve_unknown 决定。
        self.assert_not_maybe_sent(&mut tx, &delivery.message.agent_id, delivery.seq as i64)
            .await?;
        let affected = tx
            .execute(Statement::new(
                "outbox.mark_delivered",
                MARK_DELIVERED,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        commit_map(tx.commit().await)
    }

    async fn retry(&self, delivery: &Delivery, retry_at: SystemTime) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 结果未知（maybe_sent）须先核对，不得用原投递租约直接重试触发重复发送。
        self.assert_not_maybe_sent(&mut tx, &delivery.message.agent_id, delivery.seq as i64)
            .await?;
        let attempts = tx
            .query(Statement::new(
                "outbox.select_attempt",
                SELECT_ATTEMPT,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let attempt_count = attempts
            .first()
            .and_then(|row| row.int(0))
            .ok_or(OutboxError::LeaseFenced)?;
        let next_attempt = u32::try_from(attempt_count).unwrap_or(u32::MAX) + 1;
        let affected = if next_attempt >= self.params.max_sends {
            tx.execute(Statement::new(
                "outbox.dead_from_dispatching",
                DEAD_FROM_DISPATCHING,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::text("retry_budget_exhausted"),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?
        } else {
            tx.execute(Statement::new(
                "outbox.retry_pending",
                RETRY_PENDING,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::timestamp(retry_at),
                    Value::text("send_failed"),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?
        };
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        commit_map(tx.commit().await)
    }

    async fn mark_dead(&self, delivery: &Delivery, reason: &str) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 结果未知（ledger.maybe_sent）须先经 resolve_unknown 核对；不得直接置 dead。
        self.assert_not_maybe_sent(&mut tx, &delivery.message.agent_id, delivery.seq as i64)
            .await?;
        let affected = tx
            .execute(Statement::new(
                "outbox.mark_dead",
                MARK_DEAD,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::text(reason),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::InvalidState);
        }
        commit_map(tx.commit().await)
    }
}

impl<Db> OutboxConsumerExt for PgOutbox<Db>
where
    Db: LakeBase + Sync,
    Db::Tx: SqlTransaction,
{
    type Error = OutboxError<Db::Error>;

    async fn renew(&self, delivery: &Delivery) -> Result<(), Self::Error> {
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 已移交核对的投递不得续租，须经 resolve_unknown 决定。
        self.assert_not_maybe_sent(&mut tx, &delivery.message.agent_id, delivery.seq as i64)
            .await?;
        let now = self.clock.now();
        let expires = now.checked_add(self.params.lease_ttl).unwrap_or(now);
        let affected = tx
            .execute(Statement::new(
                "outbox.extend_lease",
                EXTEND_LEASE,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::text(&delivery.lease_id),
                    Value::timestamp(expires),
                    Value::timestamp(now),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        commit_map(tx.commit().await)?;
        if affected != 1 {
            return Err(OutboxError::LeaseFenced);
        }
        Ok(())
    }

    async fn mark_unknown(&self, delivery: &Delivery, reason: &str) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        let agent = &delivery.message.agent_id;
        let outbox_id = delivery.seq as i64;
        // outbox 保持 dispatching（保留租约，阻塞同一 Agent）；记录 last_error。
        let affected = tx
            .execute(Statement::new(
                "outbox.mark_unknown",
                MARK_UNKNOWN,
                vec![
                    Value::text(agent),
                    Value::BigInt(outbox_id),
                    Value::text(reason),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        // 将结果未知改道 ledger.maybe_sent（兼容假设；stable_id=outbox_id 字符串）。
        let info = self.select_for_ledger(&mut tx, agent, outbox_id).await?;
        if let Some((attempts, _)) = info {
            self.ledger_mark_maybe_sent(&mut tx, agent, outbox_id, attempts, reason, now)
                .await?;
        }
        commit_map(tx.commit().await)
    }

    async fn claim_unknown(&self, agent_id: &str) -> Result<Option<Delivery>, Self::Error> {
        let now = self.clock.now();
        let expires = now + self.params.lease_ttl;
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        // 核对对象是 ledger.maybe_sent（outbox 无 unknown 状态）；只领未持租约的行。
        let rows = tx
            .query(Statement::new(
                "ledger.claim_candidates",
                LEDGER_CLAIM_CANDIDATES,
                vec![Value::text(agent_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let Some(ledger_id) = rows.first().and_then(|row| row.text(0)).map(str::to_owned) else {
            commit_map(tx.commit().await)?;
            return Ok(None);
        };
        let lease_id = self.new_lease_id(now);
        let leased = tx
            .query(Statement::new(
                "ledger.lease",
                LEDGER_LEASE,
                vec![
                    Value::text(&ledger_id),
                    Value::text(&self.worker_id),
                    Value::text(&lease_id),
                    Value::timestamp(expires),
                    Value::timestamp(now),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let Some(row) = leased.first() else {
            let _ = tx.rollback().await;
            return Ok(None);
        };
        let outbox_id = row
            .int(0)
            .ok_or(OutboxError::InvalidMessage("corrupt ledger row"))?;
        // 按 outbox_id 取 outbox 行重建 Delivery（lease_id 用 ledger 租约）。
        let outbox_rows = tx
            .query(Statement::new(
                "outbox.select_by_outbox_id_full",
                SELECT_BY_OUTBOX_ID_FULL,
                vec![Value::text(agent_id), Value::BigInt(outbox_id)],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        let Some(outbox_row) = outbox_rows.first() else {
            let _ = tx.rollback().await;
            return Err(OutboxError::NotFound);
        };
        let (id, message) = message_from_lease_row(agent_id, outbox_row)?;
        commit_map(tx.commit().await)?;
        Ok(Some(Delivery {
            message,
            seq: id as u64,
            lease_id,
        }))
    }

    async fn resolve_unknown(
        &self,
        delivery: &Delivery,
        resolution: UnknownResolution,
    ) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        let agent = &delivery.message.agent_id;
        let outbox_id = delivery.seq as i64;
        let lease = &delivery.lease_id;
        // 先写由 ledger 租约围栏的核对结论（按 outbox_id 关联），再据此结算 outbox。
        let ledger_affected = match &resolution {
            UnknownResolution::Delivered { remote_id, .. } => {
                tx.execute(Statement::new(
                    "ledger.resolve_sent",
                    LEDGER_RESOLVE_SENT,
                    vec![
                        Value::text(agent),
                        Value::text(remote_id),
                        Value::timestamp(now),
                        Value::BigInt(outbox_id),
                        Value::text(lease),
                    ],
                ))
                .await
            }
            UnknownResolution::NotSent => {
                tx.execute(Statement::new(
                    "ledger.resolve_failed",
                    LEDGER_RESOLVE_FAILED,
                    vec![
                        Value::text(agent),
                        Value::text("not_sent"),
                        Value::timestamp(now),
                        Value::BigInt(outbox_id),
                        Value::text(lease),
                    ],
                ))
                .await
            }
            UnknownResolution::Dead { reason } => {
                tx.execute(Statement::new(
                    "ledger.resolve_failed",
                    LEDGER_RESOLVE_FAILED,
                    vec![
                        Value::text(agent),
                        Value::text(reason),
                        Value::timestamp(now),
                        Value::BigInt(outbox_id),
                        Value::text(lease),
                    ],
                ))
                .await
            }
        }
        .map_err(OutboxError::Storage)?;
        if ledger_affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        let outbox_affected = match resolution {
            UnknownResolution::Delivered {
                remote_id,
                receipt_ref,
            } => {
                tx.execute(Statement::new(
                    "outbox.resolve_delivered",
                    RESOLVE_DELIVERED,
                    vec![
                        Value::text(agent),
                        Value::BigInt(outbox_id),
                        Value::timestamp(now),
                        Value::text(remote_id),
                        Value::json(receipt_correlation(&receipt_ref)),
                    ],
                ))
                .await
            }
            UnknownResolution::NotSent => {
                tx.execute(Statement::new(
                    "outbox.resolve_not_sent",
                    RESOLVE_NOT_SENT,
                    vec![
                        Value::text(agent),
                        Value::BigInt(outbox_id),
                        Value::timestamp(now),
                    ],
                ))
                .await
            }
            UnknownResolution::Dead { reason } => {
                tx.execute(Statement::new(
                    "outbox.resolve_dead",
                    RESOLVE_DEAD,
                    vec![
                        Value::text(agent),
                        Value::BigInt(outbox_id),
                        Value::text(reason),
                        Value::timestamp(now),
                    ],
                ))
                .await
            }
        }
        .map_err(OutboxError::Storage)?;
        if outbox_affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::NotFound);
        }
        commit_map(tx.commit().await)
    }

    async fn mark_delivered_with_receipt(
        &self,
        delivery: &Delivery,
        remote_id: &str,
        receipt_ref: &str,
    ) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        let agent = &delivery.message.agent_id;
        let outbox_id = delivery.seq as i64;
        let affected = tx
            .execute(Statement::new(
                "outbox.mark_delivered_with_receipt",
                MARK_DELIVERED_RECEIPT,
                vec![
                    Value::text(agent),
                    Value::BigInt(outbox_id),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                    Value::text(remote_id),
                    Value::json(receipt_correlation(receipt_ref)),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        // 回执核对走 ledger.sent（兼容假设；stable_id=outbox_id 字符串）。
        let info = self.select_for_ledger(&mut tx, agent, outbox_id).await?;
        if let Some((_, _)) = info {
            self.ledger_mark_sent(&mut tx, agent, outbox_id, remote_id, now)
                .await?;
        }
        commit_map(tx.commit().await)
    }

    async fn release_unknown(&self, delivery: &Delivery) -> Result<(), Self::Error> {
        let now = self.clock.now();
        let mut tx = self.db.begin().await.map_err(OutboxError::Storage)?;
        let affected = tx
            .execute(Statement::new(
                "ledger.release",
                LEDGER_RELEASE,
                vec![
                    Value::text(&delivery.message.agent_id),
                    Value::BigInt(delivery.seq as i64),
                    Value::timestamp(now),
                    Value::text(&delivery.lease_id),
                ],
            ))
            .await
            .map_err(OutboxError::Storage)?;
        if affected != 1 {
            let _ = tx.rollback().await;
            return Err(OutboxError::LeaseFenced);
        }
        commit_map(tx.commit().await)
    }
}

// NotificationWriter 实现位于 notification.rs（PgNotification 包装本类型）。
