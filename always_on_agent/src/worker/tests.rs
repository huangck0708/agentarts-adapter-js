use super::invocations::{Invocation, InvokeAgent};
use super::{
    INVALID_CALLBACK_TEXT, INVALID_PAYLOAD_TEXT, MAX_SETTLE_ATTEMPTS, MISSING_SESSION_ID,
    RESERVED_SESSION_ID, RunResult, Worker, session_id, task_session_id,
};
use crate::async_test;
use crate::inbox::enqueue_api::handle_enqueue;
use crate::inbox::{ClaimedEvent, Event, EventKind, InboxWriter, PgInbox};
use crate::lakebase::Clock;
use crate::lakebase::fake::{FakeClock, FakeDb};
use crate::lakebase::time::parse_rfc3339;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

type Seen = Arc<Mutex<Vec<Invocation>>>;

struct FakeAgent {
    failure: Option<String>,
    /// 执行端返回前执行的副作用（用于在结算前注入提交失败）。
    before_result: Option<Arc<dyn Fn() + Send + Sync>>,
    seen: Seen,
}

impl FakeAgent {
    fn new(
        failure: Option<&str>,
        before_result: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> (Self, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                failure: failure.map(str::to_owned),
                before_result,
                seen: Arc::clone(&seen),
            },
            seen,
        )
    }
}

impl InvokeAgent for FakeAgent {
    type Error = String;

    fn invoke(
        &self,
        invocation: &Invocation,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.seen.lock().unwrap().push(invocation.clone());
        if let Some(arm) = &self.before_result {
            arm();
        }
        let result = match &self.failure {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        };
        ready(result)
    }
}

fn im_metadata() -> Vec<u8> {
    br#"{"provider":"im","channel_id":"c-1","bot_id":"b-1","conversation_id":"g-1","sender_id":"u-1"}"#
        .to_vec()
}

fn user_event(event_id: &str, session_id: &str, text: &str) -> Event {
    Event {
        agent_id: "agent-1".into(),
        event_id: event_id.into(),
        kind: EventKind::UserMessage {
            session_id: session_id.into(),
        },
        source_type: "im".into(),
        source_metadata: im_metadata(),
        created_at: SystemTime::UNIX_EPOCH,
        payload: format!("{{\"text\":\"{text}\"}}").into_bytes(),
    }
}

/// 任务类事件：正文位于 `payload.callback_event.text`（与仓内到期样例一致）。
fn fire_event(event_id: &str, kind: EventKind, source_type: &str, text: &str) -> Event {
    Event {
        agent_id: "agent-1".into(),
        event_id: event_id.into(),
        kind,
        source_type: source_type.into(),
        source_metadata: b"{}".to_vec(),
        created_at: SystemTime::UNIX_EPOCH,
        payload: format!(
            "{{\"timer_id\":\"{event_id}\",\"scheduled_at\":\"2026-12-22T01:00:00Z\",\"callback_event\":{{\"text\":\"{text}\"}}}}"
        )
        .into_bytes(),
    }
}

/// 默认构造的 Inbox（允许合并）：Worker 仍按单条领取。
fn default_inbox(db: &FakeDb) -> PgInbox<FakeDb> {
    PgInbox::new(db.clone(), "tenant-a", "worker-1")
}

async_test!(idle_when_no_event_is_available, {
    let db = FakeDb::new();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), default_inbox(&db), agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Idle);
    assert!(seen.lock().unwrap().is_empty());
});

async_test!(successful_invocation_completes_the_event, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "hello"))
        .await
        .unwrap();
    let event = db.snapshot().inbox[0].event_id.clone();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Done);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0],
            Invocation {
                event_id: event,
                session_id: "session-1".into(),
                prompt: "hello".into(),
            }
        );
    }
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "done");
    assert_eq!(snapshot.inbox[0].attempts, 1);
    assert!(snapshot.inbox[0].processed_at.is_some());
});

async_test!(
    default_inbox_processes_consecutive_messages_one_at_a_time,
    {
        let db = FakeDb::new();
        let inbox = default_inbox(&db);
        inbox
            .enqueue(user_event("im-1", "session-1", "one"))
            .await
            .unwrap();
        inbox
            .enqueue(user_event("im-2", "session-1", "two"))
            .await
            .unwrap();
        let ids: Vec<String> = db
            .snapshot()
            .inbox
            .iter()
            .map(|row| row.event_id.clone())
            .collect();
        let (agent, seen) = FakeAgent::new(None, None);
        let worker = Worker::new(db.clone(), inbox, agent);

        // 同一会话的连续兼容消息不会被合并成一批：每轮只处理一条。
        assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
        assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
        assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Idle);

        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].event_id, ids[0]);
            assert_eq!(seen[0].prompt, "one");
            assert_eq!(seen[1].event_id, ids[1]);
            assert_eq!(seen[1].prompt, "two");
        }
        let snapshot = db.snapshot();
        for row in &snapshot.inbox {
            assert_eq!(row.status, "done");
            assert_eq!(row.attempts, 1);
        }
    }
);

async_test!(task_events_use_independent_sessions_and_callback_text, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(fire_event(
            "fire-1",
            EventKind::ScheduleFire,
            "timer",
            "生成每日工作简报",
        ))
        .await
        .unwrap();
    inbox
        .enqueue(fire_event(
            "fire-2",
            EventKind::FollowUpFire,
            "followup",
            "提醒参加项目例会",
        ))
        .await
        .unwrap();
    let ids: Vec<String> = db
        .snapshot()
        .inbox
        .iter()
        .map(|row| row.event_id.clone())
        .collect();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    // 每个到期事件使用独立会话；正文取自 callback_event.text。
    assert_eq!(seen[0].event_id, ids[0]);
    assert_eq!(seen[0].session_id, task_session_id(&ids[0]));
    assert_eq!(seen[0].prompt, "生成每日工作简报");
    assert_eq!(seen[1].event_id, ids[1]);
    assert_eq!(seen[1].session_id, task_session_id(&ids[1]));
    assert_eq!(seen[1].prompt, "提醒参加项目例会");
    assert_ne!(seen[0].session_id, seen[1].session_id);
});

async_test!(task_events_are_claimed_before_user_messages, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "hello"))
        .await
        .unwrap();
    inbox
        .enqueue(fire_event(
            "fire-1",
            EventKind::ScheduleFire,
            "timer",
            "tick",
        ))
        .await
        .unwrap();
    let fire_id = db.snapshot().inbox[1].event_id.clone();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].event_id, fire_id);
    assert_eq!(seen[0].prompt, "tick");
    assert_eq!(seen[1].prompt, "hello");
});

async_test!(blank_session_is_failed_before_invocation, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "   ", "hello"))
        .await
        .unwrap();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Failed);
    assert!(seen.lock().unwrap().is_empty());
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(
        snapshot.inbox[0].last_error.as_deref(),
        Some(MISSING_SESSION_ID)
    );
});

async_test!(payload_without_text_is_failed_before_invocation, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    let mut event = user_event("im-1", "session-1", "ignored");
    event.payload = b"{}".to_vec();
    inbox.enqueue(event).await.unwrap();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Failed);
    assert!(seen.lock().unwrap().is_empty());
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(
        snapshot.inbox[0].last_error.as_deref(),
        Some(INVALID_PAYLOAD_TEXT)
    );
});

async_test!(timer_without_callback_text_is_failed_before_invocation, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    let mut event = fire_event("fire-1", EventKind::ScheduleFire, "timer", "ignored");
    event.payload = br#"{"timer_id":"fire-1","text":"top-level"}"#.to_vec();
    inbox.enqueue(event).await.unwrap();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Failed);
    assert!(seen.lock().unwrap().is_empty());
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(
        snapshot.inbox[0].last_error.as_deref(),
        Some(INVALID_CALLBACK_TEXT)
    );
});

async_test!(failed_invocation_marks_the_event_failed, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "hello"))
        .await
        .unwrap();
    let (agent, seen) = FakeAgent::new(Some("upstream failed"), None);
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Failed);
    assert_eq!(seen.lock().unwrap().len(), 1);
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "failed");
    assert_eq!(snapshot.inbox[0].attempts, 1);
    assert_eq!(
        snapshot.inbox[0].last_error.as_deref(),
        Some("upstream failed")
    );
    assert!(snapshot.inbox[0].processed_at.is_some());
});

async_test!(
    settlement_retries_after_commit_failure_without_reinvoking,
    {
        let db = FakeDb::new();
        let inbox = default_inbox(&db);
        inbox
            .enqueue(user_event("im-1", "session-1", "hello"))
            .await
            .unwrap();
        // 执行端成功返回前注入下一次提交失败：结算提交失败，状态未变。
        let arm_db = db.clone();
        let (agent, seen) = FakeAgent::new(None, Some(Arc::new(move || arm_db.fail_next_commit())));
        let worker = Worker::new(db.clone(), inbox, agent);

        let result = worker.run_once("agent-1").await.unwrap();

        // 核对仍归本次领取后只重试结算，不再次调用执行端。
        assert_eq!(result, RunResult::Done);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let snapshot = db.snapshot();
        assert_eq!(snapshot.inbox[0].status, "done");
        assert_eq!(snapshot.inbox[0].attempts, 1);
        assert!(snapshot.inbox[0].processed_at.is_some());
    }
);

async_test!(lost_commit_receipt_finishes_without_reinvoking, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "hello"))
        .await
        .unwrap();
    // 结算提交已生效但回执丢失：核对为已完成，直接结束。
    let arm_db = db.clone();
    let (agent, seen) = FakeAgent::new(
        None,
        Some(Arc::new(move || arm_db.lose_next_commit_receipt())),
    );
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await.unwrap();

    assert_eq!(result, RunResult::Done);
    assert_eq!(seen.lock().unwrap().len(), 1);
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "done");
    assert_eq!(snapshot.inbox[0].attempts, 1);
});

async_test!(settlement_gives_up_after_repeated_commit_failures, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "hello"))
        .await
        .unwrap();
    // 结算的每次提交都失败：重试有上限，最终返回错误，不重复调用执行端。
    let arm_db = db.clone();
    let (agent, seen) = FakeAgent::new(
        None,
        Some(Arc::new(move || {
            arm_db.fail_next_commits(MAX_SETTLE_ATTEMPTS as usize)
        })),
    );
    let worker = Worker::new(db.clone(), inbox, agent);

    let result = worker.run_once("agent-1").await;

    assert!(result.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    let snapshot = db.snapshot();
    assert_eq!(snapshot.inbox[0].status, "processing");
    assert_eq!(snapshot.inbox[0].attempts, 1);
});

async_test!(sample_fire_events_flow_from_enqueue_to_invocation, {
    let db = FakeDb::new();
    // 固定时钟取在两个样例的计划时刻之后。
    let clock = Arc::new(FakeClock::new(
        parse_rfc3339("2026-12-22T02:00:00Z").unwrap(),
    ));
    let inbox = PgInbox::new(db.clone(), "tenant-a", "worker-1").with_clock(clock.clone());
    for sample in [
        include_str!("../../docs/examples/schedule-fire.json"),
        include_str!("../../docs/examples/followup-fire.json"),
    ] {
        let response = handle_enqueue(
            &inbox,
            "agent-a",
            sample.as_bytes(),
            "timer-scope",
            clock.now(),
        )
        .await;
        assert_eq!(
            response.status,
            202,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
    }
    let ids: Vec<String> = db
        .snapshot()
        .inbox
        .iter()
        .map(|row| row.event_id.clone())
        .collect();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    assert_eq!(worker.run_once("agent-a").await.unwrap(), RunResult::Done);
    assert_eq!(worker.run_once("agent-a").await.unwrap(), RunResult::Done);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    // 同优先级按 available_at 升序：followup 样例（12-21）先于 schedule 样例（12-22）。
    assert_eq!(seen[0].event_id, ids[1]);
    assert_eq!(seen[0].session_id, task_session_id(&ids[1]));
    assert_eq!(seen[0].prompt, "提醒参加项目例会");
    assert_eq!(seen[1].event_id, ids[0]);
    assert_eq!(seen[1].session_id, task_session_id(&ids[0]));
    assert_eq!(seen[1].prompt, "生成每日工作简报");
    for row in &db.snapshot().inbox {
        assert_eq!(row.status, "done");
    }
});

async_test!(claim_receipt_loss_does_not_block_subsequent_events, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(user_event("im-1", "session-1", "one"))
        .await
        .unwrap();
    inbox
        .enqueue(user_event("im-2", "session-1", "two"))
        .await
        .unwrap();
    let ids: Vec<String> = db
        .snapshot()
        .inbox
        .iter()
        .map(|row| row.event_id.clone())
        .collect();
    let (agent, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), inbox, agent);

    // 首次领取的提交回执丢失：回查恢复后照常执行，两条消息各执行一次。
    db.lose_next_commit_receipt();
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Idle);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].event_id, ids[0]);
    assert_eq!(seen[0].prompt, "one");
    assert_eq!(seen[1].event_id, ids[1]);
    assert_eq!(seen[1].prompt, "two");
    for row in &db.snapshot().inbox {
        assert_eq!(row.status, "done");
        assert_eq!(row.attempts, 1);
    }
});

async_test!(replayed_task_keeps_the_same_session_id, {
    let db = FakeDb::new();
    let inbox = default_inbox(&db);
    inbox
        .enqueue(fire_event(
            "fire-1",
            EventKind::ScheduleFire,
            "timer",
            "tick",
        ))
        .await
        .unwrap();
    let row_id = db.snapshot().inbox[0].id;
    let event = db.snapshot().inbox[0].event_id.clone();
    // 首次执行失败 -> failed；运维重放后再次执行，会话 ID 保持不变。
    let (failing, _seen) = FakeAgent::new(Some("upstream failed"), None);
    let worker = Worker::new(db.clone(), inbox, failing);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Failed);

    let ops = PgInbox::new(db.clone(), "tenant-a", "ops");
    ops.replay("agent-1", row_id).await.unwrap();

    let (ok, seen) = FakeAgent::new(None, None);
    let worker = Worker::new(db.clone(), default_inbox(&db), ok);
    assert_eq!(worker.run_once("agent-1").await.unwrap(), RunResult::Done);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].event_id, event);
    assert_eq!(seen[0].session_id, task_session_id(&event));
    assert_eq!(db.snapshot().inbox[0].status, "done");
});

#[test]
fn normal_session_in_task_namespace_is_rejected_before_invocation() {
    // 入队已拒绝 task- 前缀会话；此处兜底拦截绕过入队的行（直接构造领取结果）。
    let claimed = ClaimedEvent {
        id: 1,
        event: user_event("im-1", "task-1", "hello"),
    };
    assert_eq!(session_id(&claimed), Err(RESERVED_SESSION_ID));
    // 任务类事件派生的会话不受影响。
    let task = ClaimedEvent {
        id: 1,
        event: fire_event("fire-1", EventKind::ScheduleFire, "timer", "tick"),
    };
    assert_eq!(session_id(&task).unwrap(), task_session_id("fire-1"));
    // 普通会话正常放行。
    let normal = ClaimedEvent {
        id: 2,
        event: user_event("im-2", "session-1", "hello"),
    };
    assert_eq!(session_id(&normal).unwrap(), "session-1");
}
