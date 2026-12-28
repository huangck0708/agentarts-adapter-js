//! Inbox × LakeBase 契约集成测试（内存 FakeDb；验证语义而非 SQL 文本）。覆盖：
//! 五元组去重与语义冲突、审批决策读回判重/判冲突、Agent 级单活与令牌围栏、
//! complete/fail/renew（租约过期围栏与领取前回收）、claim_one 单条领取、settlement 归属核对、
//! 运维重放（含次数耗尽拒绝）与列表、租户隔离。
use super::store::ScopedInboxWriter;
use super::{
    Claim, EnqueueResult, Event, EventKind, InboxConsumer, InboxError, InboxWriter, PgInbox,
    Settlement,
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

/// 无会话的任务类事件（trigger / schedule_fire / followup_fire）。
fn fire_event(event_id: &str, kind: EventKind, source_type: &str) -> Event {
    let mut fire = user_event(event_id, "tick");
    fire.kind = kind;
    fire.source_type = source_type.into();
    fire.source_metadata = b"{}".to_vec();
    fire.payload = b"{}".to_vec();
    fire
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
    // 租约未过期期间，其他 worker 不得领取。
    assert!(worker_b.claim("agent-1").await.unwrap().is_none());
    // 即便同一 worker 也不能重复领取（事件已 processing）。
    assert!(worker_a.claim("agent-1").await.unwrap().is_none());
});

async_test!(claims_are_reclaimed_after_ttl, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(writer.tracked_leases(), 1);

    // 超过租约 TTL 后，过期的 processing 行回到 pending，可被重新领取。
    clock.advance(Duration::from_secs(100_000));
    let reclaimed = writer.claim("agent-1").await.unwrap().expect("reclaim");
    assert_eq!(reclaimed.events[0].event_id, claim.events[0].event_id);
    assert_eq!(db.snapshot().inbox[0].status, "processing");
    assert_eq!(db.snapshot().inbox[0].attempts, 2);
});

async_test!(complete_fenced_after_lease_expiry, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();

    // 租约过期后 complete 被围栏，事件保持 processing 等待回收。
    clock.advance(Duration::from_secs(100_000));
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        writer.complete(&mut tx, &claim).await.unwrap_err(),
        InboxError::LeaseFenced
    ));
    tx.rollback().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "processing");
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

async_test!(renew_extends_lease_and_fail_marks_failed, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();

    // renew 在租约到期前延长租约，随后仍可完成。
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

    // 领取时 attempts+1，fail 后为 1。
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    writer.fail(&claim, "handler_error").await.unwrap();
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(snapshot.inbox[0].attempts, 1);
    // 单活以未过期的 processing 行判定；failed 行不阻塞后续领取。

    // 运维重放：failed -> pending，按 identity event_id 定位，保留 attempts 计数。
    let event_id = snapshot.inbox[0].event_id;
    writer.replay("agent-1", event_id).await.unwrap();
    let row = &db.snapshot().inbox[0];
    assert_eq!(row.status, "pending");
    assert_eq!(row.attempts, 1);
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

async_test!(fire_events_claim_before_user_messages, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    // 持续有普通消息等待时，到期事件（priority 0，值越小越优先）仍先被领取。
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    writer.enqueue(user_event("im-2", "world")).await.unwrap();
    writer
        .enqueue(fire_event("fire-1", EventKind::ScheduleFire, "timer"))
        .await
        .unwrap();
    writer
        .enqueue(fire_event("fire-2", EventKind::FollowUpFire, "followup"))
        .await
        .unwrap();
    writer.enqueue(user_event("im-3", "again")).await.unwrap();

    let first = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].event.event_id, "fire-1");
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &first).await.unwrap();
    tx.commit().await.unwrap();

    let second = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].event.event_id, "fire-2");
    assert!(matches!(
        second.events[0].event.kind,
        EventKind::FollowUpFire
    ));
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &second).await.unwrap();
    tx.commit().await.unwrap();

    // 到期事件处理完后才轮到普通消息；连续兼容消息合并成一批。
    let third = writer.claim("agent-1").await.unwrap().unwrap();
    let ids: Vec<&str> = third
        .events
        .iter()
        .map(|claimed| claimed.event.event_id.as_str())
        .collect();
    assert_eq!(ids, vec!["im-1", "im-2", "im-3"]);
});

async_test!(claim_one_never_merges, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    writer.enqueue(user_event("im-2", "world")).await.unwrap();

    // 默认 claim 会合并连续兼容消息；claim_one 每次只领取队首一条。
    let first = writer.claim_one("agent-1").await.unwrap().unwrap();
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].event.event_id, "im-1");
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &first).await.unwrap();
    tx.commit().await.unwrap();

    let second = writer.claim_one("agent-1").await.unwrap().unwrap();
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].event.event_id, "im-2");
    // 平台事件实例 ID 随领取暴露。
    assert!(second.events[0].event_id > first.events[0].event_id);
    // 第二条仍在 processing：单活检查下不再领取。
    assert!(writer.claim_one("agent-1").await.unwrap().is_none());
});

async_test!(enqueue_rejects_reserved_task_session_namespace, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    // 普通会话不得占用任务保留命名空间（task- 前缀），避免与派生的任务会话重名。
    for session in ["task-1", "task-999", "task-"] {
        let mut event = user_event("im-1", "hello");
        event.kind = EventKind::UserMessage {
            session_id: session.into(),
        };
        assert!(matches!(
            writer.enqueue(event).await.unwrap_err(),
            InboxError::InvalidEvent(_)
        ));
    }
    // 相近但不在命名空间内的会话仍可入队。
    for session in ["task", "tasking-1", "my-task-1", "session-1"] {
        let mut event = user_event("im-ok", "hello");
        event.event_id = format!("im-{session}");
        event.kind = EventKind::UserMessage {
            session_id: session.into(),
        };
        assert_eq!(
            writer.enqueue(event).await.unwrap(),
            EnqueueResult::Accepted
        );
    }
});

async_test!(claim_one_recovers_when_commit_receipt_is_lost, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    writer.enqueue(user_event("im-2", "world")).await.unwrap();

    // 领取提交已生效但回执丢失：回查确认仍归本次领取，恢复登记并交出 Claim。
    db.lose_next_commit_receipt();
    let first = writer.claim_one("agent-1").await.unwrap().unwrap();
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].event.event_id, "im-1");
    assert_eq!(db.snapshot().inbox[0].status, "processing");
    // 恢复的 Claim 可正常结算（进程内租约已登记）。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &first).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.snapshot().inbox[0].status, "done");

    // 第二条不受影响，照常领取并结算。
    let second = writer.claim_one("agent-1").await.unwrap().unwrap();
    assert_eq!(second.events[0].event.event_id, "im-2");
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &second).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(db.snapshot().inbox[1].status, "done");
});

async_test!(claim_one_returns_none_when_commit_did_not_land, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();

    // 领取提交失败（未落库）：回查确认未提交，返回 None，事件保持 pending。
    db.fail_next_commit();
    assert!(writer.claim_one("agent-1").await.unwrap().is_none());
    assert_eq!(db.snapshot().inbox[0].status, "pending");
    assert_eq!(db.snapshot().inbox[0].attempts, 0);
    // 下一轮重新领取成功。
    let claim = writer.claim_one("agent-1").await.unwrap().unwrap();
    assert_eq!(claim.events[0].event.event_id, "im-1");
});

async_test!(settlement_reports_ownership_and_completion, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1");
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    assert_eq!(writer.settlement(&claim).await.unwrap(), Settlement::Owned);

    // 令牌不匹配（租约被取代）视为 Lost。
    let superseded = Claim {
        agent_id: claim.agent_id.clone(),
        lease_id: "other-lease".into(),
        events: claim.events.clone(),
    };
    assert_eq!(
        writer.settlement(&superseded).await.unwrap(),
        Settlement::Lost
    );

    // 提交失败：状态未变，仍归本次领取，可重试结算。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    db.fail_next_commit();
    assert!(tx.commit().await.is_err());
    assert_eq!(writer.settlement(&claim).await.unwrap(), Settlement::Owned);

    // 提交已生效但回执丢失：库中已是 done，核对为 Completed。
    let mut tx = db.begin().await.unwrap();
    writer.complete(&mut tx, &claim).await.unwrap();
    db.lose_next_commit_receipt();
    assert!(tx.commit().await.is_err());
    assert_eq!(
        writer.settlement(&claim).await.unwrap(),
        Settlement::Completed
    );

    // 已被改写为 failed 的事件不再归本次领取。
    writer.enqueue(user_event("im-2", "world")).await.unwrap();
    let claim2 = writer.claim("agent-1").await.unwrap().unwrap();
    writer.fail(&claim2, "handler_error").await.unwrap();
    assert_eq!(writer.settlement(&claim2).await.unwrap(), Settlement::Lost);

    // 空领取（伪造 Claim）没有可核对的事件。
    let forged = Claim {
        agent_id: "agent-1".into(),
        lease_id: "forged-lease".into(),
        events: Vec::new(),
    };
    assert_eq!(writer.settlement(&forged).await.unwrap(), Settlement::Lost);
});

async_test!(replay_rejects_exhausted_budget, {
    let db = FakeDb::new();
    let writer = inbox(&db, "w-1").with_params(super::InboxParams {
        max_attempts: 1,
        ..Default::default()
    });
    writer.enqueue(user_event("im-1", "hello")).await.unwrap();
    let claim = writer.claim("agent-1").await.unwrap().unwrap();
    writer.fail(&claim, "handler_error").await.unwrap();
    let event_id = db.snapshot().inbox[0].event_id;

    // 恰好达到上限：重放被拒绝，事件保持 failed，不会回到永远无法领取的 pending。
    assert!(matches!(
        writer.replay("agent-1", event_id).await.unwrap_err(),
        InboxError::BudgetExhausted
    ));
    let row = &db.snapshot().inbox[0];
    assert_eq!(row.status, "failed");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.max_attempts, 1);

    // 不存在的事件仍为 NotFound。
    assert!(matches!(
        writer
            .replay("agent-1", event_id + 1_000)
            .await
            .unwrap_err(),
        InboxError::NotFound
    ));
});

// #3：available_at 用服务端时钟；调用方未来自带 created_at 不致事件永久 pending。
async_test!(future_created_at_is_claimable_via_server_clock, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    let mut event = user_event("future-1", "hello");
    event.created_at = T0 + Duration::from_secs(10_000_000);
    assert_eq!(
        writer.enqueue(event).await.unwrap(),
        EnqueueResult::Accepted
    );
    let row = &db.snapshot().inbox[0];
    // available_at = 服务端时钟（微秒），created_at 保留来源时间戳。
    assert_eq!(row.available_at, 1_000_000_000);
    assert_eq!(row.created_at, 10_000_000_000_000);
    let claim = writer.claim("agent-1").await.unwrap().expect("claimable");
    assert_eq!(claim.events[0].event.event_id, "future-1");
});

// #4：授权有效期已过的 approval_reply 拒绝入队；未过期则正常入队。
async_test!(expired_approval_rejected_at_enqueue, {
    let db = FakeDb::new();
    let clock = Arc::new(FakeClock::new(T0 + Duration::from_secs(1_000)));
    let writer = inbox_at(&db, "w-1", clock.clone());
    let mut expired = approval_event("appr-1", "call-1", "allow");
    expired.payload =
        br#"{"call_id":"call-1","decision":"allow","operator_id":"alice","expires_at":"1970-01-01T00:01:40Z"}"#
            .to_vec();
    assert!(matches!(
        writer.enqueue(expired).await.unwrap_err(),
        InboxError::InvalidEvent("approval expired")
    ));
    assert_eq!(db.snapshot().inbox.len(), 0);
    let mut valid = approval_event("appr-2", "call-2", "allow");
    valid.payload =
        br#"{"call_id":"call-2","decision":"allow","operator_id":"alice","expires_at":"1970-01-01T01:00:00Z"}"#
            .to_vec();
    assert_eq!(
        writer.enqueue(valid).await.unwrap(),
        EnqueueResult::Accepted
    );
});
