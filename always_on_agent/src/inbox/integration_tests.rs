//! Inbox × LakeBase 契约集成测试（内存 FakeDb；验证语义而非 SQL 文本）。覆盖：
//! 五元组去重与语义冲突、审批决策读回判重/判冲突、Agent 级单活与令牌围栏、
//! complete/fail/renew（B9 无过期/续租/回收）、运维重放与列表、租户隔离。
use super::store::ScopedInboxWriter;
use super::{
    Claim, EnqueueResult, Event, EventKind, InboxConsumer, InboxError, InboxWriter, PgInbox,
};
use crate::async_test;
use crate::lakebase::fake::{FakeClock, FakeDb};
use crate::lakebase::{LakeBase, Transaction};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const T0: SystemTime = UNIX_EPOCH;

fn im_metadata() -> Vec<u8> {
    br#"{"provider":"im","channel_id":"c-1","bot_id":"b-1","conversation_id":"g-1","sender_id":"u-1"}"#.to_vec()
}

fn user_event(event_id: &str, text: &str) -> Event {
    Event {
        agent_id: "agent-1".into(),
        event_id: event_id.into(),
        kind: EventKind::UserMessage {
            session_id: "session-1".into(),
        },
        source_type: "im".into(),
        source_metadata: im_metadata(),
        created_at: T0,
        payload: format!("{{\"text\":\"{text}\"}}").into_bytes(),
    }
}

fn approval_event(event_id: &str, call_id: &str, decision: &str) -> Event {
    Event {
        agent_id: "agent-1".into(),
        event_id: event_id.into(),
        kind: EventKind::ApprovalReply {
            session_id: "session-1".into(),
            call_id: call_id.into(),
        },
        source_type: "callback".into(),
        source_metadata: br#"{"provider":"im","channel_id":"c-1","bot_id":"b-1","conversation_id":"g-1","sender_id":"approver"}"#.to_vec(),
        created_at: T0,
        payload: format!("{{\"call_id\":\"{call_id}\",\"decision\":\"{decision}\",\"operator_id\":\"alice\"}}")
            .into_bytes(),
    }
}

fn inbox(db: &FakeDb, worker: &str) -> PgInbox<FakeDb> {
    PgInbox::new(db.clone(), "tenant-a", worker)
}

fn inbox_at(db: &FakeDb, worker: &str, clock: Arc<FakeClock>) -> PgInbox<FakeDb> {
    inbox(db, worker).with_clock(clock)
}

async_test!(enqueue_accepted_then_duplicate, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    let event = user_event("im-1", "hello");
    assert_eq!(
        writer.enqueue(event.clone()).await.unwrap(),
        EnqueueResult::Accepted
    );
    assert_eq!(
        writer.enqueue(event).await.unwrap(),
        EnqueueResult::Duplicate
    );
    assert_eq!(db.snapshot().inbox.len(), 1);
});

async_test!(same_key_different_content_is_conflict, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let err = writer
        .enqueue(user_event("im-1", "tampered"))
        .await
        .unwrap_err();
    assert!(matches!(err, InboxError::IdempotencyConflict));
    assert_eq!(db.snapshot().inbox.len(), 1);
});

async_test!(trace_and_retry_fields_do_not_break_dedup, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let mut retried = user_event("im-1", "hello");
    retried.payload = br#"{"text":"hello","trace_id":"t-9","retry_seq":4}"#.to_vec();
    assert_eq!(
        writer.enqueue(retried).await.unwrap(),
        EnqueueResult::Duplicate
    );
});

async_test!(scoped_writer_scope_is_part_of_dedup_key, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    let event = user_event("im-1", "hello");
    writer
        .enqueue_scoped(event.clone(), "binding-x")
        .await
        .unwrap();
    // 默认导出的范围与显式绑定范围不同，故这是另一来源域中的新事件。
    assert_eq!(
        writer.enqueue(event.clone()).await.unwrap(),
        EnqueueResult::Accepted
    );
    // 以相同显式范围重放 -> Duplicate。
    assert_eq!(
        writer.enqueue_scoped(event, "binding-x").await.unwrap(),
        EnqueueResult::Duplicate
    );
    assert_eq!(db.snapshot().inbox.len(), 2);
});

async_test!(approval_decision_stored_with_event, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    assert_eq!(
        writer
            .enqueue(approval_event("cb-1", "call-1", "allow"))
            .await
            .unwrap(),
        EnqueueResult::Accepted
    );
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox.len(), 1);
    // 决策、操作者与来源 event_id 与事件本体一同存储（决策在 payload，来源 ID 在 extra_metadata）。
    let row = &snapshot.inbox[0];
    assert_eq!(row.event_type, "approval_reply");
    let payload = crate::inbox::json::Json::parse(&row.payload).unwrap();
    assert_eq!(payload.str_field("decision"), Some("allow"));
    assert_eq!(payload.str_field("operator_id"), Some("alice"));
    assert_eq!(payload.str_field("call_id"), Some("call-1"));
    let extra = crate::inbox::json::Json::parse(&row.extra_metadata).unwrap();
    assert_eq!(extra.str_field("source_event_id"), Some("cb-1"));
});

async_test!(
    approval_replay_same_decision_duplicate_conflicting_decision_rejected,
    {
        let db = FakeDb::new();
        let writer = inbox(&db, "w-1");
        writer
            .enqueue(approval_event("cb-1", "call-1", "allow"))
            .await
            .unwrap();
        // 同决策重放（不同 event_id）-> Duplicate；不新增事件行。
        assert_eq!(
            writer
                .enqueue(approval_event("cb-2", "call-1", "allow"))
                .await
                .unwrap(),
            EnqueueResult::Duplicate
        );
        // 冲突决策 -> DecisionConflict；不新增事件行。
        let err = writer
            .enqueue(approval_event("cb-3", "call-1", "deny"))
            .await
            .unwrap_err();
        assert!(matches!(err, InboxError::DecisionConflict));
        let snapshot = db.snapshot();
        assert_eq!(snapshot.inbox.len(), 1);
        // 唯一的 approval_reply 事件仍承载 allow（冲突决策被拒，无新增行）。
        let payload = crate::inbox::json::Json::parse(&snapshot.inbox[0].payload).unwrap();
        assert_eq!(payload.str_field("decision"), Some("allow"));
    }
);

async_test!(invalid_events_rejected_before_storage, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    // ScheduleFire 在结构上无法携带 session_id（会话挂在 EventKind 上）；
    // UnexpectedSession 是 HTTP 层错误，见 enqueue_api::tests::fire_with_session_is_unexpected_session。
    let mut fire = user_event("t-1", "tick");
    fire.kind = EventKind::ScheduleFire;
    fire.source_type = "timer".into();
    fire.source_metadata = b"{}".to_vec();
    fire.payload = b"{}".to_vec();
    assert_eq!(fire.kind.session_id(), None);
    assert_eq!(writer.enqueue(fire).await.unwrap(), EnqueueResult::Accepted);
    // source_type 与事件类别不一致。
    let mut mismatch = user_event("im-2", "x");
    mismatch.source_type = "timer".into();
    assert!(matches!(
        writer.enqueue(mismatch).await.unwrap_err(),
        InboxError::InvalidEvent(_)
    ));
    // 空 event_id 被拒绝。
    assert!(matches!(
        writer.enqueue(user_event("", "x")).await.unwrap_err(),
        InboxError::InvalidEvent(_)
    ));
    // I1：Trigger 经 Handler 路径接受（source_type=trigger）。
    let mut trigger = user_event("tr-1", "x");
    trigger.kind = EventKind::Trigger;
    trigger.source_type = "trigger".into();
    assert_eq!(
        writer.enqueue(trigger).await.unwrap(),
        EnqueueResult::Accepted
    );
    // 超限载荷被拒绝。
    let strict = inbox(&db, "w-1").with_params(super::InboxParams {
        payload_limit_bytes: 8,
        ..Default::default()
    });
    assert!(matches!(
        strict
            .enqueue(user_event("big-1", "0123456789abcdef"))
            .await
            .unwrap_err(),
        InboxError::InvalidEvent(_)
    ));
    // 仅有效的 fire 与 trigger 事件被存储；其余在写入前即被拒绝。
    assert_eq!(db.snapshot().inbox.len(), 2);
});

async_test!(trigger_and_web_sources_accepted, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    // I2：用户消息允许 web 来源（集合成员判定，非单值相等）。
    let mut web = user_event("web-1", "hi");
    web.source_type = "web".into();
    assert_eq!(writer.enqueue(web).await.unwrap(), EnqueueResult::Accepted);
    // I1：Trigger 接受。
    let mut trigger = user_event("tr-1", "x");
    trigger.kind = EventKind::Trigger;
    trigger.source_type = "trigger".into();
    assert_eq!(
        writer.enqueue(trigger).await.unwrap(),
        EnqueueResult::Accepted
    );
    assert_eq!(db.snapshot().inbox.len(), 2);
});

async_test!(claim_is_single_active_per_agent, {
    let db = FakeDb::new();
    let worker_a = inbox(&db, "w-a");
    let worker_b = inbox(&db, "w-b");
    worker_a.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = worker_a.claim("agent-1").await.unwrap().expect("claim");
    assert_eq!(claim.events.len(), 1);
    // 存在 processing 行期间，其他 worker 不得领取（无过期条件，B9）。
    assert!(worker_b.claim("agent-1").await.unwrap().is_none());
    // 即便同一 worker 也不能重复领取（事件已 processing）。
    assert!(worker_a.claim("agent-1").await.unwrap().is_none());
});

async_test!(claims_have_no_ttl_eviction, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(writer.tracked_leases(), 1);

    // B9：无租约过期/回收。时钟大幅前进后事件仍 processing，不可重新领取，
    // 进程内租约条目不被淘汰（无 TTL）。
    clock.advance(Duration::from_secs(100_000));
    assert!(writer.claim("agent-1").await.unwrap().is_none());
    assert_eq!(writer.tracked_leases(), 1);
    assert_eq!(db.snapshot().inbox[0].status, "processing");

    // complete 不删除进程内条目（提交结果未知时仍可重试）；fail 才删除。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(writer.tracked_leases(), 1);
    assert_eq!(db.snapshot().inbox[0].status, "done");
});

async_test!(complete_fenced_by_token_not_expiry, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();

    // B9：时钟前进不围栏（无 lease_expires_at 条件）；complete 仍成功。
    clock.advance(Duration::from_secs(100_000));
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "done");

    // 已 done 的事件重复 complete -> 影响行数 0 -> LeaseFenced（令牌/状态围栏）。
    let mut tx = db.begin().await.unwrap();
    let err = writer.complete(&mut tx, &claim).await.unwrap_err();
    assert!(matches!(err, InboxError::LeaseFenced));
    tx.rollback().await.unwrap();
});

async_test!(complete_in_caller_transaction_and_commit_unknown, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();

    // 调用者事务回滚 -> 事件保持 processing（complete 不自行提交）。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "processing");

    // 提交失败 -> CommitUnknown；状态不变。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    db.fail_next_commit();
    let err = tx.commit().await.unwrap_err();
    assert!(!err.0.is_empty());
    assert_eq!(db.snapshot().inbox[0].status, "processing");

    // 重试 complete（同一租约仍有效）-> 提交成功，转 done。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "done");
});

async_test!(renew_is_noop_and_fail_marks_failed, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();

    // B9/C1：renew 仅校验归属、不写库（无续租）。时钟前进后仍可完成。
    clock.advance(Duration::from_secs(70));
    writer.renew(&claim).await.unwrap();
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "done");

    // 第二个事件走 fail 路径。
    writer.enqueue(user_event("im-2", "world")).await.unwrap();
    let claim2 = writer.claim("agent-1").await.unwrap().unwrap();
    writer.fail(&claim2, "handler_error").await.unwrap();
    let row = &db.snapshot().inbox[1];
    assert_eq!(row.status, "failed");
    assert_eq!(row.last_error.as_deref(), Some("handler_error"));
    // fail 删除进程内租约条目。
    assert_eq!(writer.tracked_leases(), 1);
});

async_test!(forged_claim_is_fenced, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let forged = Claim {
        agent_id: "agent-1".into(),
        lease_id: "forged-lease".into(),
        events: Vec::new(),
    };
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        writer.complete(&mut tx, &forged).await.unwrap_err(),
        InboxError::LeaseFenced
    ));
    tx.rollback().await.unwrap();
    assert!(matches!(
        writer.fail(&forged, "x").await.unwrap_err(),
        InboxError::LeaseFenced
    ));
    // renew 对未知租约同样围栏。
    assert!(matches!(
        writer.renew(&forged).await.unwrap_err(),
        InboxError::LeaseFenced
    ));
});

async_test!(fail_then_replay_preserves_attempts, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1").with_params(super::InboxParams {
        max_attempts: 2,
        ..Default::default()
    });
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();

    // B9：无过期回收。领取后直接 fail -> failed（本期不自增 attempts）。
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    writer.fail(&claim, "handler_error").await.unwrap();
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(snapshot.inbox[0].attempts, 0);
    // 单活以 status='processing' 判定（SELECT_ACTIVE_LEASE）；failed 行不阻塞后续领取，
    // 故无需清除 lease_token（B9 保留归属围栏令牌）。

    // 运维重放：failed -> pending，按 identity event_id 定位，保留 attempts 计数。
    let event_id = snapshot.inbox[0].event_id;
    writer.replay("agent-1", event_id).await.unwrap();
    let row = &db.snapshot().inbox[0];
    assert_eq!(row.status, "pending");
    assert_eq!(row.attempts, 0);
    // 重放非 failed 行 -> NotFound。
    assert!(matches!(
        writer.replay("agent-1", event_id).await.unwrap_err(),
        InboxError::NotFound
    ));
    // 重放后可重新领取。
    assert!(writer.claim("agent-1").await.unwrap().is_some());
});

async_test!(list_events_filters_by_status_and_session, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let mut other_session = user_event("im-2", "world");
    other_session.kind = EventKind::UserMessage {
        session_id: "session-2".into(),
    };
    writer.enqueue(other_session).await.unwrap();
    let all = writer.list_events("agent-1", None, None, 10).await.unwrap();
    assert_eq!(all.len(), 2);
    let filtered = writer
        .list_events("agent-1", Some("pending"), Some("session-2"), 10)
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);
    // source_event_id 为来源侧 ID；event_id 为平台 identity 主键（i64）。
    assert_eq!(filtered[0].source_event_id, "im-2");
});

async_test!(tenant_isolation_between_databases, {
    // 每租户一库：不同 FakeDb 实例即不同租户库；事件互不可见。
    let db_a = FakeDb::new();
    let db_b = FakeDb::new();
    let writer_a = inbox(&db_a, "w-1");
    let writer_b = PgInbox::new(db_b.clone(), "tenant-b", "w-1");
    writer_a.enqueue(user_event("im-1", "hello")).await.unwrap();
    // 同一 event_id 在另一租户库中是全新事件。
    assert_eq!(
        writer_b.enqueue(user_event("im-1", "hello")).await.unwrap(),
        EnqueueResult::Accepted
    );
    assert!(writer_b.claim("agent-1").await.unwrap().is_some());
    assert_eq!(db_a.snapshot().inbox[0].status, "pending");
    assert!(
        writer_a
            .list_events("agent-1", None, None, 10)
            .await
            .unwrap()
            .len()
            == 1
    );
});

async_test!(fire_events_priority_and_batch_claim, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    let mut fire = user_event("fire-1", "tick");
    fire.kind = EventKind::ScheduleFire;
    fire.source_type = "timer".into();
    fire.source_metadata = b"{}".to_vec();
    fire.payload = b"{}".to_vec();
    writer.enqueue(fire).await.unwrap();
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    // fire 优先级 0 先于普通消息优先级 10；不可合并的队首产生单事件批。
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(claim.events[0].event_id, "fire-1");
    assert!(matches!(claim.events[0].kind, EventKind::ScheduleFire));
    assert_eq!(claim.events.len(), 1);
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    tx.commit().await.unwrap();
    let claim2 = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(claim2.events[0].event_id, "im-1");
});
