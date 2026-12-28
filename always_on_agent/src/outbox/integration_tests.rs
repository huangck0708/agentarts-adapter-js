//! Outbox × LakeBase 契约集成测试（内存 FakeDb）。覆盖：C2 不去重入队（至少一次）、
//! 单语句 NOT EXISTS dispatching 互斥下的每 Agent 串行 outbox_id 排序、Agent 级队头阻塞、
//! 退避与预算、结果未知改道 ledger 核对、租约过期围栏、令牌围栏、通知四项校验与限流、
//! HTTP 装配。
//!
//! 此处断言的列映射：attempts, dispatching, provider_message_id, last_error；
//! message_id/kind/receipt_ref/thread_id 存于 correlation。outbox 无「unknown」状态——
//! 结果未知经 ledger.maybe_sent/sent/failed 断言。outbox_id 由数据库 IDENTITY 分配。
//! 每 Agent 串行投递：无紧急插队、依赖或按目标轮询。
use super::notification::{CheckedNotificationWriter, PgNotification, SendOutcome};
use super::notification_api::handle_send;
use super::reconciler::{ReconcileOutcome, RemoteLedger, RemoteReceipt, UnknownReconciler};
use super::store::{
    EnqueueOutcome, OutboundMessage, OutboxConsumerExt, OutboxError, OutboxSpecWriter, PgOutbox,
    UnknownResolution,
};
use super::{Delivery, Message, OutboxConsumer, OutboxParams, OutboxWriter, Target};
use crate::async_test;
use crate::lakebase::fake::{FakeClock, FakeDb, LedgerRow, OutboxRow};
use crate::lakebase::time::Clock;
use crate::lakebase::{LakeBase, Transaction};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn im_message(message_id: &str, thread_id: &str, conversation: &str) -> Message {
    Message {
        agent_id: "agent-1".into(),
        session_id: "session-1".into(),
        message_id: message_id.into(),
        target: Target::ImMessage {
            thread_id: thread_id.into(),
        },
        payload: format!(
            "{{\"text\":\"{message_id}\",\"delivery_metadata\":{{\"provider\":\"colink\",\"channel_id\":\"c-1\",\"bot_id\":\"b-1\",\"conversation_id\":\"{conversation}\"}}}}"
        )
        .into_bytes(),
    }
}

fn spec(message: Message) -> OutboundMessage {
    OutboundMessage {
        delivery_metadata:
            br#"{"provider":"colink","channel_id":"c-1","bot_id":"b-1","conversation_id":"g-1"}"#
                .to_vec(),
        message,
        kind: "final".into(),
    }
}

/// 从 correlation(jsonb) 读取字符串成员（message_id/kind/receipt_ref 无专列）。
fn corr_field(row: &OutboxRow, key: &str) -> Option<String> {
    crate::inbox::json::Json::parse(&row.correlation)
        .ok()
        .and_then(|j| j.str_field(key).map(str::to_owned))
}

struct Harness {
    db: FakeDb,
    clock: Arc<FakeClock>,
    outbox: PgOutbox<FakeDb>,
}

impl Harness {
    fn new() -> Self {
        Self::with_params(OutboxParams::default())
    }

    fn with_params(params: OutboxParams) -> Self {
        let db = FakeDb::new();
        let clock = Arc::new(FakeClock::new(at(1_000)));
        let outbox = PgOutbox::new(db.clone(), "tenant-a", "w-1")
            .with_params(params)
            .with_clock(clock.clone());
        Self { db, clock, outbox }
    }

    async fn enqueue(&self, message: Message) {
        let mut tx = self.db.begin().await.unwrap();
        self.outbox.enqueue(&mut tx, message).await.unwrap();
        tx.commit().await.unwrap();
    }

    async fn enqueue_spec(&self, spec: OutboundMessage) -> EnqueueOutcome {
        let mut tx = self.db.begin().await.unwrap();
        let outcome = self.outbox.enqueue_spec(&mut tx, spec).await.unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn claim(&self) -> Option<Delivery> {
        self.outbox.claim_next("agent-1").await.unwrap()
    }

    /// 按来源 message_id（存于 correlation）定位 outbox 行。
    fn row(&self, message_id: &str) -> OutboxRow {
        self.db
            .snapshot()
            .outbox
            .into_iter()
            .find(|row| corr_field(row, "message_id").as_deref() == Some(message_id))
            .expect("row")
    }

    /// 按来源 message_id 经 outbox_id 关联定位 ledger 行（stable_id = outbox_id 字符串）。
    fn ledger_row(&self, message_id: &str) -> Option<LedgerRow> {
        let outbox_id = self.row(message_id).outbox_id;
        self.db
            .snapshot()
            .ledger
            .into_iter()
            .find(|l| l.outbox_id == Some(outbox_id) && l.effect_type == "outbox_delivery")
    }
}

async_test!(enqueue_creates_new_row_each_time_no_dedup, {
    let h = Harness::new();
    // C2：Outbox 不去重（至少一次）；每次 enqueue 建新消息，无 stable_id 唯一键。
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let outcome = h.enqueue_spec(spec(im_message("m-1", "t-A", "g-1"))).await;
    assert!(matches!(outcome, EnqueueOutcome::Accepted { .. }));
    assert_eq!(h.db.snapshot().outbox.len(), 3);
});

async_test!(worker_enqueue_only_accepts_im_targets, {
    let h = Harness::new();
    let mut message = im_message("m-1", "t-A", "g-1");
    message.target = Target::WebInject {
        session_id: "session-1".into(),
    };
    let mut tx = h.db.begin().await.unwrap();
    let err = h.outbox.enqueue(&mut tx, message).await.unwrap_err();
    assert!(matches!(err, OutboxError::InvalidMessage(_)));
    tx.rollback().await.unwrap();
    assert!(h.db.snapshot().outbox.is_empty());
});

async_test!(per_agent_serial_strict_order_and_exclusive_dispatch, {
    let h = Harness::new();
    // 不同目标（t-A/t-B）但同一 Agent：严格 outbox_id 队首串行，无按目标轮询。
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    h.enqueue(im_message("m-2", "t-B", "g-2")).await;
    h.enqueue(im_message("m-3", "t-A", "g-1")).await;

    let d1 = h.claim().await.unwrap();
    assert_eq!(d1.message.message_id, "m-1");
    // 单语句 NOT EXISTS dispatching 互斥：m-1 在途 -> 整个 Agent 阻塞（不同目标的 m-2 也领不到）。
    assert!(h.claim().await.is_none());
    h.outbox.mark_delivered(&d1).await.unwrap();

    let d2 = h.claim().await.unwrap();
    assert_eq!(d2.message.message_id, "m-2"); // 严格 outbox_id，非轮询
    assert!(h.claim().await.is_none());
    h.outbox.mark_delivered(&d2).await.unwrap();

    let d3 = h.claim().await.unwrap();
    assert_eq!(d3.message.message_id, "m-3");
    h.outbox.mark_delivered(&d3).await.unwrap();
    assert!(h.claim().await.is_none());
    assert_eq!(h.row("m-1").status, "done");
    assert_eq!(h.row("m-2").status, "done");
    assert_eq!(h.row("m-3").status, "done");
});

async_test!(agent_head_of_line_backoff_blocks_subsequent, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    h.enqueue(im_message("m-2", "t-A", "g-1")).await;
    let d1 = h.claim().await.unwrap();
    let retry_at = h.clock.now() + Duration::from_secs(10);
    h.outbox.retry(&d1, retry_at).await.unwrap();
    assert_eq!(h.row("m-1").status, "pending");
    // Agent 级队头阻塞：队首 m-1 退避中 -> m-2 不得插队。
    assert!(h.claim().await.is_none());
    h.clock.advance(Duration::from_secs(11));
    let again = h.claim().await.unwrap();
    assert_eq!(again.message.message_id, "m-1");
    h.outbox.mark_delivered(&again).await.unwrap();
    let d2 = h.claim().await.unwrap();
    assert_eq!(d2.message.message_id, "m-2");
});

async_test!(retry_backoff_blocks_until_due_then_receipt_completes, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    let retry_at = h.clock.now() + Duration::from_secs(10);
    h.outbox.retry(&delivery, retry_at).await.unwrap();
    let row = h.row("m-1");
    assert_eq!(row.status, "pending");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.last_error.as_deref(), Some("send_failed"));
    // 退避未到期 -> 不可领取。
    assert!(h.claim().await.is_none());
    h.clock.advance(Duration::from_secs(11));
    let again = h.claim().await.unwrap();
    assert_eq!(again.message.message_id, "m-1");
    h.outbox
        .mark_delivered_with_receipt(&again, "remote-9", "receipt-9")
        .await
        .unwrap();
    let row = h.row("m-1");
    assert_eq!(row.status, "done");
    assert_eq!(row.provider_message_id.as_deref(), Some("remote-9"));
    // receipt_ref 无专列；存于 correlation.receipt_ref。
    assert_eq!(
        corr_field(&row, "receipt_ref").as_deref(),
        Some("receipt-9")
    );
    // 回执核对走 ledger.sent。
    assert_eq!(h.ledger_row("m-1").unwrap().status, "sent");
});

async_test!(retry_budget_exhaustion_moves_to_dead, {
    let h = Harness::with_params(OutboxParams {
        max_sends: 2,
        ..Default::default()
    });
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let d1 = h.claim().await.unwrap();
    h.outbox.retry(&d1, h.clock.now()).await.unwrap();
    assert_eq!(h.row("m-1").status, "pending");
    let d2 = h.claim().await.unwrap();
    // 第 2 次失败达到 max_sends=2 -> dead。
    h.outbox.retry(&d2, h.clock.now()).await.unwrap();
    let row = h.row("m-1");
    assert_eq!(row.status, "dead");
    assert_eq!(row.last_error.as_deref(), Some("retry_budget_exhausted"));
    assert!(h.claim().await.is_none());
});

async_test!(unknown_requires_verification_before_resolution, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    h.outbox
        .mark_unknown(&delivery, "network_timeout")
        .await
        .unwrap();
    // 无 outbox unknown 状态：保持 dispatching（阻塞同一 Agent）；结果未知改道 ledger。
    let row = h.row("m-1");
    assert_eq!(row.status, "dispatching");
    // 结果未知不计入发送失败尝试（attempts 只由 retry/dead 递增）。
    assert_eq!(row.attempts, 0);
    assert_eq!(h.ledger_row("m-1").unwrap().status, "maybe_sent");
    // dispatching 队首不在正常领取候选内，且不得直接置 dead（须先核对）。
    assert!(h.claim().await.is_none());
    assert!(matches!(
        h.outbox.mark_dead(&delivery, "x").await.unwrap_err(),
        OutboxError::InvalidState
    ));

    // 核对通道领取（对象是 ledger.maybe_sent）-> 确认未发送 -> 回到 pending 重投。
    let check = h.outbox.claim_unknown("agent-1").await.unwrap().unwrap();
    assert_eq!(check.message.message_id, "m-1");
    h.outbox
        .resolve_unknown(&check, UnknownResolution::NotSent)
        .await
        .unwrap();
    assert_eq!(h.row("m-1").status, "pending");
    assert_eq!(h.ledger_row("m-1").unwrap().status, "failed");
    let redelivery = h.claim().await.unwrap();
    h.outbox.mark_delivered(&redelivery).await.unwrap();
    assert_eq!(h.row("m-1").status, "done");
});

async_test!(unknown_resolutions_delivered_and_dead, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    h.enqueue(im_message("m-2", "t-A", "g-1")).await;

    let d1 = h.claim().await.unwrap();
    h.outbox.mark_unknown(&d1, "timeout").await.unwrap();
    let c1 = h.outbox.claim_unknown("agent-1").await.unwrap().unwrap();
    h.outbox
        .resolve_unknown(
            &c1,
            UnknownResolution::Delivered {
                remote_id: "remote-1".into(),
                receipt_ref: "receipt-1".into(),
            },
        )
        .await
        .unwrap();
    let row = h.row("m-1");
    assert_eq!(row.status, "done");
    assert_eq!(row.provider_message_id.as_deref(), Some("remote-1"));
    assert_eq!(
        corr_field(&row, "receipt_ref").as_deref(),
        Some("receipt-1")
    );
    let ledger = h.ledger_row("m-1").unwrap();
    assert_eq!(ledger.status, "sent");
    assert_eq!(ledger.provider_message_id.as_deref(), Some("remote-1"));

    let d2 = h.claim().await.unwrap();
    h.outbox.mark_unknown(&d2, "timeout").await.unwrap();
    let c2 = h.outbox.claim_unknown("agent-1").await.unwrap().unwrap();
    h.outbox
        .resolve_unknown(
            &c2,
            UnknownResolution::Dead {
                reason: "channel_revoked".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(h.row("m-2").status, "dead");
    assert_eq!(h.ledger_row("m-2").unwrap().status, "failed");
    assert!(h.outbox.claim_unknown("agent-1").await.unwrap().is_none());
});

async_test!(lease_expiry_fences_settlement, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    // 租约过期后 renew 与结算均被围栏，行保持 dispatching 等待人工处置。
    h.clock.advance(Duration::from_secs(100_000));
    assert!(matches!(
        h.outbox.renew(&delivery).await.unwrap_err(),
        OutboxError::LeaseFenced
    ));
    assert!(matches!(
        h.outbox.mark_delivered(&delivery).await.unwrap_err(),
        OutboxError::LeaseFenced
    ));
    assert_eq!(h.row("m-1").status, "dispatching");
});

enum LedgerReply {
    Delivered(RemoteReceipt),
    NotSent,
    Failing(&'static str),
}

struct StubLedger(LedgerReply);

impl RemoteLedger for StubLedger {
    type Error = &'static str;

    fn lookup(
        &self,
        _agent_id: &str,
        _message_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<RemoteReceipt>, Self::Error>> + Send {
        let reply = match &self.0 {
            LedgerReply::Delivered(receipt) => Ok(Some(receipt.clone())),
            LedgerReply::NotSent => Ok(None),
            LedgerReply::Failing(reason) => Err(*reason),
        };
        async move { reply }
    }
}

fn reconciler(h: &Harness) -> UnknownReconciler<FakeDb> {
    UnknownReconciler::new(
        PgOutbox::new(h.db.clone(), "tenant-a", "w-1").with_clock(h.clock.clone()),
    )
}

async_test!(reconciler_settles_unknown_delivery_from_ledger, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    h.outbox.mark_unknown(&delivery, "timeout").await.unwrap();

    let ledger = StubLedger(LedgerReply::Delivered(RemoteReceipt {
        remote_id: "remote-7".into(),
        receipt_ref: "receipt-7".into(),
    }));
    let outcome = reconciler(&h)
        .reconcile_once(&ledger, "agent-1")
        .await
        .unwrap();
    assert_eq!(outcome, ReconcileOutcome::Delivered { seq: delivery.seq });
    let row = h.row("m-1");
    assert_eq!(row.status, "done");
    assert_eq!(row.provider_message_id.as_deref(), Some("remote-7"));
    assert_eq!(h.ledger_row("m-1").unwrap().status, "sent");

    // 队列已无待核实行。
    assert_eq!(
        reconciler(&h)
            .reconcile_once(&StubLedger(LedgerReply::NotSent), "agent-1")
            .await
            .unwrap(),
        ReconcileOutcome::Idle
    );
});

async_test!(reconciler_requeues_after_explicit_unknown_when_absent, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    // outbox 不回收过期行；结果未知由 mark_unknown 显式改道 ledger，再由对账确认未发送 -> pending 重投。
    h.outbox.mark_unknown(&delivery, "timeout").await.unwrap();
    let outcomes = reconciler(&h)
        .maintain_once(&StubLedger(LedgerReply::NotSent), "agent-1")
        .await
        .unwrap();
    assert_eq!(
        outcomes.first(),
        Some(&ReconcileOutcome::NotSent { seq: delivery.seq })
    );
    assert_eq!(h.row("m-1").status, "pending");
    assert_eq!(h.row("m-1").attempts, 0);
    assert_eq!(h.ledger_row("m-1").unwrap().status, "failed");
    assert!(h.claim().await.is_some());
});

async_test!(reconciler_defers_then_abandons_after_ttl, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    h.outbox.mark_unknown(&delivery, "timeout").await.unwrap();
    let reconciler = reconciler(&h);

    // 远端查询失败不等于未发送：对账等待阈值内保持 maybe_sent，不重发也不判死。
    let deferred = reconciler
        .reconcile_once(&StubLedger(LedgerReply::Failing("ledger 503")), "agent-1")
        .await
        .unwrap();
    match deferred {
        ReconcileOutcome::Deferred { seq, reason } => {
            assert_eq!(seq, delivery.seq);
            assert!(reason.contains("503"));
        }
        other => panic!("expected Deferred, got {other:?}"),
    }
    assert_eq!(h.row("m-1").status, "dispatching");
    assert_eq!(h.ledger_row("m-1").unwrap().status, "maybe_sent");

    h.clock.advance(Duration::from_secs(1_801));
    let abandoned = reconciler
        .reconcile_once(&StubLedger(LedgerReply::Failing("ledger 503")), "agent-1")
        .await
        .unwrap();
    assert_eq!(abandoned, ReconcileOutcome::Abandoned { seq: delivery.seq });
    assert_eq!(h.row("m-1").status, "dead");
    assert_eq!(h.ledger_row("m-1").unwrap().status, "failed");
});

async_test!(forged_delivery_is_fenced, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let mut delivery = h.claim().await.unwrap();
    delivery.lease_id = "forged".into();
    assert!(matches!(
        h.outbox.mark_delivered(&delivery).await.unwrap_err(),
        OutboxError::LeaseFenced
    ));
    assert!(matches!(
        h.outbox.retry(&delivery, h.clock.now()).await.unwrap_err(),
        OutboxError::LeaseFenced
    ));
    assert_eq!(h.row("m-1").status, "dispatching");
});

async_test!(commit_unknown_leaves_state_unchanged_and_retryable, {
    let h = Harness::new();
    let mut tx = h.db.begin().await.unwrap();
    h.outbox
        .enqueue_spec(&mut tx, spec(im_message("m-1", "t-A", "g-1")))
        .await
        .unwrap();
    h.db.fail_next_commit();
    assert!(tx.commit().await.is_err());
    assert!(h.db.snapshot().outbox.is_empty());
    // 重试入队成功。
    let outcome = h.enqueue_spec(spec(im_message("m-1", "t-A", "g-1"))).await;
    assert!(matches!(outcome, EnqueueOutcome::Accepted { .. }));
});

async_test!(notification_no_dedup_each_send_accepted, {
    let h = Harness::new();
    h.db.seed_session("agent-1", "session-1");
    let notifier = PgNotification::new(
        PgOutbox::new(h.db.clone(), "tenant-a", "w-1").with_clock(h.clock.clone()),
        "agent-1",
    )
    .with_clock(h.clock.clone());
    // C2：通知不去重；同一 message_id 两次发送均 Accepted（不同 seq），落两行。
    let message = im_message("n-1", "t-A", "g-1");
    let first = notifier.send_checked(message.clone()).await.unwrap();
    let second = notifier.send_checked(message).await.unwrap();
    match (first, second) {
        (SendOutcome::Accepted { seq: a }, SendOutcome::Accepted { seq: b }) => {
            assert_ne!(a, b);
        }
        other => panic!("expected two Accepted, got {other:?}"),
    }
    assert_eq!(h.db.snapshot().outbox.len(), 2);
});

async_test!(notification_validates_agent_session_target_and_rate, {
    let h = Harness::new();
    // 兼容假设：会话校验用 inbox_events 存在性（seed_session 插入一条最小 inbox 事件）。
    h.db.seed_session("agent-1", "session-1");
    h.db.seed_session("agent-1", "session-closed");
    let notifier = PgNotification::new(
        PgOutbox::new(h.db.clone(), "tenant-a", "w-1").with_clock(h.clock.clone()),
        "agent-1",
    )
    .with_clock(h.clock.clone());

    // 正常发送（C2 不去重，重复发送另见 notification_no_dedup_each_send_accepted）。
    let message = im_message("n-1", "t-A", "g-1");
    assert!(matches!(
        notifier.send_checked(message).await.unwrap(),
        SendOutcome::Accepted { .. }
    ));

    // Agent 绑定不匹配。
    let mut other_agent = im_message("n-2", "t-A", "g-1");
    other_agent.agent_id = "agent-2".into();
    assert!(matches!(
        notifier.send_checked(other_agent).await.unwrap_err(),
        OutboxError::Forbidden(_)
    ));
    // 会话不属于该 Agent（inbox_events 无此 agent+session）。
    let mut unknown_session = im_message("n-3", "t-A", "g-1");
    unknown_session.session_id = "session-x".into();
    assert!(matches!(
        notifier.send_checked(unknown_session).await.unwrap_err(),
        OutboxError::Forbidden(_)
    ));
    // 缺口：关闭状态无数据源，故存在性假设下已播种的 session-closed 被接受
    // （无法区分关闭）。本次发送消耗一个限流令牌。
    let mut closed = im_message("n-4", "t-A", "g-1");
    closed.session_id = "session-closed".into();
    assert!(matches!(
        notifier.send_checked(closed).await.unwrap(),
        SendOutcome::Accepted { .. }
    ));
    // 目标白名单：审批卡不得走通知通道。
    let mut card = im_message("n-5", "t-A", "g-1");
    card.target = Target::ImCard {
        recipient: "g-1".into(),
        call_id: "call-1".into(),
    };
    assert!(matches!(
        notifier.send_checked(card).await.unwrap_err(),
        OutboxError::Forbidden(_)
    ));

    // 限流：窗口内满 10 条后拒绝（n-1 与 n-4(closed) 共 2 条；再 8 条达 10）。
    for index in 0..8 {
        let message = im_message(&format!("rate-{index}"), "t-A", "g-1");
        notifier.send_checked(message).await.unwrap();
    }
    let overflow = im_message("rate-overflow", "t-A", "g-1");
    assert!(matches!(
        notifier.send_checked(overflow).await.unwrap_err(),
        OutboxError::RateLimited
    ));
    // 窗口滑出后恢复。
    h.clock.advance(Duration::from_secs(61));
    let after = im_message("rate-after", "t-A", "g-1");
    assert!(matches!(
        notifier.send_checked(after).await.unwrap(),
        SendOutcome::Accepted { .. }
    ));
    assert_eq!(
        corr_field(&h.row("n-1"), "kind").as_deref(),
        Some("notification")
    );
});

async_test!(http_send_maps_outcomes_and_errors, {
    let h = Harness::new();
    h.db.seed_session("agent-1", "session-1");
    let notifier = PgNotification::new(
        PgOutbox::new(h.db.clone(), "tenant-a", "w-1").with_clock(h.clock.clone()),
        "agent-1",
    )
    .with_clock(h.clock.clone());

    let body = br#"{"session_id":"session-1","message_id":"http-1","thread_id":"t-A","payload":{"text":"hi"}}"#;
    let response = handle_send(&notifier, "agent-1", body).await;
    assert_eq!(response.status, 202);
    let parsed = crate::inbox::json::Json::parse(&response.body).unwrap();
    assert_eq!(parsed.str_field("status"), Some("accepted"));
    assert_eq!(
        parsed.get("duplicate"),
        Some(&crate::inbox::json::Json::Bool(false))
    );
    assert!(matches!(
        parsed.get("seq"),
        Some(crate::inbox::json::Json::Number(_))
    ));

    // C2：重放不去重 -> 仍 accepted、duplicate:false（新行）。
    let response = handle_send(&notifier, "agent-1", body).await;
    assert_eq!(response.status, 202);
    let parsed = crate::inbox::json::Json::parse(&response.body).unwrap();
    assert_eq!(
        parsed.get("duplicate"),
        Some(&crate::inbox::json::Json::Bool(false))
    );

    // 非法 body -> 400；未知会话 -> 403。
    assert_eq!(
        handle_send(&notifier, "agent-1", b"not json").await.status,
        400
    );
    let forbidden =
        br#"{"session_id":"session-x","message_id":"http-2","thread_id":"t-A","payload":{}}"#;
    assert_eq!(
        handle_send(&notifier, "agent-1", forbidden).await.status,
        403
    );

    // thread_id 缺省表示会话本身（空值），不得改写为执行会话 ID。
    let no_thread = br#"{"session_id":"session-1","message_id":"http-3","payload":{"text":"hi"}}"#;
    assert_eq!(
        handle_send(&notifier, "agent-1", no_thread).await.status,
        202
    );
    assert_eq!(
        corr_field(&h.row("http-3"), "thread_id").as_deref(),
        Some("")
    );
    // 显式空串同样是合法的「会话本身」。
    let empty_thread = br#"{"session_id":"session-1","message_id":"http-4","thread_id":"","payload":{"text":"hi"}}"#;
    assert_eq!(
        handle_send(&notifier, "agent-1", empty_thread).await.status,
        202
    );
});

async_test!(tenant_isolation_between_outbox_databases, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let other_db = FakeDb::new();
    let other = PgOutbox::new(other_db.clone(), "tenant-b", "w-1");
    let mut tx = other_db.begin().await.unwrap();
    other
        .enqueue(&mut tx, im_message("m-1", "t-A", "g-1"))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // 两个租户库相互独立：同一 message_id 互不干扰（隔离边界即库边界，outbox_id 各自自增）。
    assert_eq!(h.db.snapshot().outbox.len(), 1);
    assert_eq!(other_db.snapshot().outbox.len(), 1);
    assert!(other.claim_next("agent-1").await.unwrap().is_some());
    assert_eq!(h.row("m-1").status, "pending");
});

// #10：结果未知（maybe_sent）移交核对后，原投递租约不得 retry/renew/mark_delivered（防重复发送）。
async_test!(maybe_sent_blocks_retry_renew_and_delivered, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    h.outbox
        .mark_unknown(&delivery, "network_timeout")
        .await
        .unwrap();
    assert_eq!(h.ledger_row("m-1").unwrap().status, "maybe_sent");
    assert!(matches!(
        h.outbox.retry(&delivery, h.clock.now()).await.unwrap_err(),
        OutboxError::InvalidState
    ));
    assert!(matches!(
        h.outbox.renew(&delivery).await.unwrap_err(),
        OutboxError::InvalidState
    ));
    assert!(matches!(
        h.outbox.mark_delivered(&delivery).await.unwrap_err(),
        OutboxError::InvalidState
    ));
    // 仍保持 dispatching 阻塞，须先经核对通道决定。
    assert_eq!(h.row("m-1").status, "dispatching");
    assert!(h.claim().await.is_none());
});

// #11：retry 回到 pending 后，旧 dispatching 句柄不得把消息置 dead（取消已安排的重试）。
async_test!(stale_handle_cannot_dead_pending_after_retry, {
    let h = Harness::new();
    h.enqueue(im_message("m-1", "t-A", "g-1")).await;
    let delivery = h.claim().await.unwrap();
    h.outbox.retry(&delivery, h.clock.now()).await.unwrap();
    assert_eq!(h.row("m-1").status, "pending");
    // 旧句柄（行已非 dispatching）mark_dead 须被拒，pending 重试安排不被取消。
    assert!(matches!(
        h.outbox.mark_dead(&delivery, "stale").await.unwrap_err(),
        OutboxError::InvalidState
    ));
    assert_eq!(h.row("m-1").status, "pending");
    let d2 = h.claim().await.unwrap();
    h.outbox.mark_delivered(&d2).await.unwrap();
    assert_eq!(h.row("m-1").status, "done");
});

// #13：扩展层访问器按 outbox_id 取回投递上下文（conversation_id/channel/bot），冻结 Target 不携带。
async_test!(delivery_context_exposes_routing_metadata, {
    let h = Harness::new();
    h.enqueue_spec(spec(im_message("m-1", "t-A", "g-1"))).await;
    let outbox_id = h.row("m-1").outbox_id;
    let context = h
        .outbox
        .delivery_context("agent-1", outbox_id)
        .await
        .unwrap();
    assert_eq!(context.str_field("conversation_id"), Some("g-1"));
    assert_eq!(context.str_field("channel_id"), Some("c-1"));
    assert_eq!(context.str_field("bot_id"), Some("b-1"));
    assert_eq!(context.str_field("thread_id"), Some("t-A"));
    // 不存在的 outbox_id -> NotFound。
    assert!(matches!(
        h.outbox
            .delivery_context("agent-1", 999_999)
            .await
            .unwrap_err(),
        OutboxError::NotFound
    ));
});
