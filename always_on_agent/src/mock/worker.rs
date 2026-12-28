//! 用真实公共接口连接本地替身。只模拟一个事件一轮执行，事务外调用执行端。
use super::{Queues, SettlementError};
use crate::{
    api_handler::WorkerSignal,
    async_delivery::inbox::{Claim, EventKind, ExecutionFailure, InboxConsumer},
    async_delivery::outbox::{Dependency, OutputContext, Priority, WorkerContent, WorkerOutput},
    async_delivery::worker::{
        WorkerDependencies,
        invocations::{ApprovalPolicy, InvokeAgent, RunOutcome},
    },
    bucket::StoreError,
    delivery::Route,
    session_log::{SessionEvent, SessionKey, SessionReader},
};
use std::time::{Duration, SystemTime};

struct Runtime;
impl SessionReader for Runtime {
    type Error = StoreError;
    async fn snapshot(
        &self,
        _: &SessionKey,
        _: Option<SystemTime>,
    ) -> Result<Vec<SessionEvent>, StoreError> {
        Ok(Vec::new())
    }
}
impl InvokeAgent for Runtime {
    type Error = StoreError;
    async fn invoke(&self, claim: &Claim) -> Result<RunOutcome, StoreError> {
        let [e] = claim.events.as_slice() else {
            return Err(StoreError);
        };
        let route: Route = serde_json::from_slice(&e.source_metadata).map_err(|_| StoreError)?;
        let [id] = claim.source_keys.as_slice() else {
            return Err(StoreError);
        };
        let session_id = claim.execution_session_id.clone();
        let timed = matches!(e.kind, EventKind::ScheduleFire | EventKind::FollowUpFire);
        let body: serde_json::Value = serde_json::from_slice(&e.payload).map_err(|_| StoreError)?;
        if matches!(
            e.kind,
            EventKind::Mention { .. } | EventKind::UserMessage { .. }
        ) && body["text"] == "/mock-approval"
        {
            return Ok(RunOutcome::Question {
                session_id,
                call_id: format!("call-{id}"),
                question: b"Mock approval".to_vec(),
                policy: ApprovalPolicy {
                    policy_version: 1,
                    authorized_approvers: vec![route.sender_id],
                    expires_at: chrono::Utc::now() + chrono::Duration::minutes(30),
                },
            });
        }
        Ok(RunOutcome::Final {
            session_id,
            output: if timed {
                b"Mock timer result".to_vec()
            } else {
                b"Mock worker result".to_vec()
            },
        })
    }
}

pub async fn worker_step(queue: &Queues) -> Result<bool, SettlementError> {
    let deps = WorkerDependencies {
        database: queue.clone(),
        inbox: queue.clone(),
        outbox: queue.clone(),
        sessions: Runtime,
        agent: Runtime,
    };
    let Some(claim) = deps.inbox.claim(queue.agent_id()).await? else {
        return Ok(false);
    };
    let event = &claim.events[0];
    let id = &claim.source_keys[0];
    let outcome = match deps.agent.invoke(&claim).await {
        Ok(outcome) => outcome,
        Err(e) => {
            deps.inbox
                .fail(
                    &claim,
                    ExecutionFailure::RetryAt(SystemTime::now() + Duration::from_secs(10)),
                )
                .await?;
            return Err(e.into());
        }
    };
    let output = match outcome {
        RunOutcome::Silent { .. } => None,
        RunOutcome::Question {
            session_id,
            call_id,
            question,
            policy,
        } => Some((
            session_id,
            Priority::Urgent,
            WorkerContent::Approval {
                call_id,
                callback_anchor_id: format!("card-{id}"),
                text: String::from_utf8(question).map_err(|_| StoreError)?,
                policy,
            },
        )),
        RunOutcome::Final { session_id, output } => {
            let text = String::from_utf8(output).map_err(|_| StoreError)?;
            if matches!(
                event.kind,
                EventKind::FollowUpFire | EventKind::ScheduleFire
            ) {
                Some((
                    session_id,
                    Priority::Urgent,
                    WorkerContent::Reminder { text },
                ))
            } else {
                Some((
                    session_id,
                    Priority::Normal,
                    WorkerContent::Final {
                        text,
                        artifact_ref: None,
                    },
                ))
            }
        }
    };
    let output = if let Some((session_id, priority, content)) = output {
        let delivery_metadata =
            serde_json::from_slice(&event.source_metadata).map_err(|_| StoreError)?;
        let context = OutputContext {
            agent_id: event.agent_id.clone(),
            session_id,
            message_id: format!("out-{id}"),
            delivery_metadata,
            trace_id: event.trace_id.clone(),
        };
        let dependency = if priority == Priority::Urgent {
            Dependency::Independent
        } else {
            Dependency::Unspecified
        };
        Some(WorkerOutput {
            context,
            content,
            priority,
            dependency,
        })
    } else {
        None
    };
    deps.settle(&claim, output).await?;
    Ok(true)
}

pub async fn run_worker(queue: Queues, signal: WorkerSignal) {
    run_worker_until(queue, signal, std::future::pending()).await
}

pub async fn run_worker_until(queue: Queues, signal: WorkerSignal, stop: impl Future<Output = ()>) {
    tokio::pin!(stop);
    loop {
        // 一旦领取，先结束本次短事务。退出信号到达后不再领取下一条。
        tokio::select! {biased; _=&mut stop=>break, _=std::future::ready(())=>{}}
        match worker_step(&queue).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => tracing::error!(%error, "mock worker failed, polling again"),
        }
        tokio::select! {
            _=&mut stop=>break,
            _=signal.0.notified()=>{},
            _=tokio::time::sleep(Duration::from_secs(1))=>{}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api_handler::{ApiHandler, Caller, Handler, HandlerDependencies},
        async_delivery::{
            outbox::{OutboxWriter, WriteError},
            worker::SettlementWrites,
        },
        correlation::Bindings,
        delivery::{Instance, InstanceBound},
        lakebase::LakeBase,
        mock::{FileBucket, MockTx},
    };

    struct Database(Queues);
    struct Outputs(Queues);
    impl InstanceBound for Database {
        fn instance(&self) -> &Instance {
            self.0.instance()
        }
    }
    impl InstanceBound for Outputs {
        fn instance(&self) -> &Instance {
            self.0.instance()
        }
    }
    impl LakeBase for Database {
        type Error = SettlementError;
        type Tx = MockTx;
        async fn begin(&self) -> Result<MockTx, SettlementError> {
            self.0.begin().await
        }
    }
    impl SettlementWrites for Database {}
    impl OutboxWriter for Outputs {
        type Tx = MockTx;
        async fn enqueue(&self, tx: &mut MockTx, output: WorkerOutput) -> Result<(), WriteError> {
            OutboxWriter::enqueue(&self.0, tx, output).await
        }
    }

    #[tokio::test]
    async fn distinct_database_inbox_and_outbox_must_share_scope_and_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let bucket = FileBucket::open(dir.path()).unwrap();
        let instance = Instance {
            tenant_id: "tenant-demo".into(),
            agent_id: "agent-a".into(),
        };
        let q = Queues::new(bucket.clone(), instance.clone());
        let h = Handler {
            instance: instance.clone(),
            deps: HandlerDependencies {
                inbox: q.clone(),
                correlation: Bindings(bucket.clone()),
                wake: WorkerSignal::default(),
            },
        };
        h.handle((
            Caller::Timer {
                instance: instance.clone(),
                registration_domain: "domain".into(),
            },
            serde_json::from_str(include_str!("../../docs/examples/followup-fire.json")).unwrap(),
        ))
        .await
        .unwrap();
        let claim = q.claim("agent-a").await.unwrap().unwrap();
        let mut deps = WorkerDependencies {
            database: Database(q.clone()),
            inbox: q.clone(),
            outbox: Outputs(Queues::new(
                bucket,
                Instance {
                    tenant_id: "other".into(),
                    ..instance
                },
            )),
            sessions: Runtime,
            agent: Runtime,
        };
        assert!(matches!(
            deps.settle(&claim, None).await,
            Err(SettlementError::Invalid)
        ));
        deps.outbox = Outputs(q.clone());
        let output = WorkerOutput {
            context: OutputContext {
                agent_id: "agent-a".into(),
                session_id: claim.execution_session_id.clone(),
                message_id: "m".into(),
                delivery_metadata: serde_json::from_slice(&claim.events[0].source_metadata)
                    .unwrap(),
                trace_id: "t".into(),
            },
            content: WorkerContent::Reminder {
                text: "test".into(),
            },
            priority: Priority::Normal,
            dependency: Dependency::Unspecified,
        };
        deps.settle(&claim, Some(output)).await.unwrap();
        assert!(q.claim("agent-a").await.unwrap().is_none());
        assert_eq!(q.rows().await.unwrap().len(), 1);
    }

    // 只注入结算阶段的错误，fail 和下一次 claim 仍然走持久化队列。
    #[derive(Clone, Copy, Debug)]
    enum Fault {
        Begin,
        Enqueue,
        Complete,
        Commit,
        Rollback,
        Unknown,
        Stale,
    }

    impl crate::lakebase::Transaction for Fault {
        type Error = SettlementError;
        async fn commit(self) -> Result<(), Self::Error> {
            Err(match self {
                Self::Commit => StoreError.into(),
                Self::Unknown => SettlementError::CommitUnknown,
                Self::Stale => SettlementError::Stale,
                _ => panic!("unexpected commit: {self:?}"),
            })
        }
        async fn rollback(self) -> Result<(), Self::Error> {
            match self {
                Self::Rollback => Err(StoreError.into()),
                Self::Enqueue | Self::Complete => Ok(()),
                _ => panic!("unexpected rollback: {self:?}"),
            }
        }
    }

    #[derive(Clone, Copy)]
    struct FailingStore<'a>(&'a Queues, Fault);
    impl InstanceBound for FailingStore<'_> {
        fn instance(&self) -> &Instance {
            self.0.instance()
        }
    }
    impl LakeBase for FailingStore<'_> {
        type Error = SettlementError;
        type Tx = Fault;
        async fn begin(&self) -> Result<Fault, SettlementError> {
            match self.1 {
                Fault::Begin => Err(StoreError.into()),
                stage => Ok(stage),
            }
        }
    }
    impl SettlementWrites for FailingStore<'_> {}
    impl OutboxWriter for FailingStore<'_> {
        type Tx = Fault;
        async fn enqueue(&self, tx: &mut Fault, _: WorkerOutput) -> Result<(), WriteError> {
            match tx {
                Fault::Enqueue => Err(WriteError::Unavailable),
                Fault::Rollback => Err(WriteError::Conflict),
                _ => Ok(()),
            }
        }
    }
    impl InboxConsumer for FailingStore<'_> {
        type Tx = Fault;
        type Error = StoreError;
        async fn claim(&self, id: &str) -> Result<Option<Claim>, StoreError> {
            self.0.claim(id).await
        }
        async fn renew(&self, c: &Claim) -> Result<(), StoreError> {
            self.0.renew(c).await
        }
        async fn complete(&self, tx: &mut Fault, _: &Claim) -> Result<(), StoreError> {
            if matches!(tx, Fault::Complete) {
                Err(StoreError)
            } else {
                Ok(())
            }
        }
        async fn fail(&self, c: &Claim, reason: ExecutionFailure) -> Result<(), StoreError> {
            self.0.fail(c, reason).await
        }
    }

    #[tokio::test]
    async fn settlement_releases_only_definite_failures_even_when_rollback_fails() {
        for fault in [
            Fault::Begin,
            Fault::Enqueue,
            Fault::Complete,
            Fault::Commit,
            Fault::Rollback,
            Fault::Unknown,
            Fault::Stale,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let bucket = FileBucket::open(dir.path()).unwrap();
            let instance = Instance {
                tenant_id: "tenant-demo".into(),
                agent_id: "agent-a".into(),
            };
            let q = Queues::new(bucket.clone(), instance.clone());
            let handler = Handler {
                instance: instance.clone(),
                deps: HandlerDependencies {
                    inbox: q.clone(),
                    correlation: Bindings(bucket),
                    wake: WorkerSignal::default(),
                },
            };
            for domain in ["first", "second"] {
                handler
                    .handle((
                        Caller::Timer {
                            instance: instance.clone(),
                            registration_domain: domain.into(),
                        },
                        serde_json::from_str(include_str!(
                            "../../docs/examples/followup-fire.json"
                        ))
                        .unwrap(),
                    ))
                    .await
                    .unwrap();
            }
            let store = FailingStore(&q, fault);
            let deps = WorkerDependencies {
                database: store,
                inbox: store,
                outbox: store,
                sessions: Runtime,
                agent: Runtime,
            };
            let first = q.claim("agent-a").await.unwrap().unwrap();
            let output = WorkerOutput {
                context: OutputContext {
                    agent_id: first.agent_id.clone(),
                    session_id: first.execution_session_id.clone(),
                    message_id: "m".into(),
                    delivery_metadata: serde_json::from_slice(&first.events[0].source_metadata)
                        .unwrap(),
                    trace_id: "t".into(),
                },
                content: WorkerContent::Reminder {
                    text: "test".into(),
                },
                priority: Priority::Normal,
                dependency: Dependency::Unspecified,
            };
            let start = SystemTime::now();
            let err = deps.settle(&first, Some(output)).await.unwrap_err();
            let reason = q.failure(&first.source_keys[0]).await.unwrap();
            match fault {
                Fault::Unknown | Fault::Stale => {
                    assert!(matches!(
                        (fault, err),
                        (Fault::Unknown, SettlementError::CommitUnknown)
                            | (Fault::Stale, SettlementError::Stale)
                    ));
                    assert!(reason.is_none());
                    assert!(q.claim("agent-a").await.unwrap().is_none());
                    continue;
                }
                Fault::Rollback => {
                    assert!(matches!(err, SettlementError::Output(WriteError::Conflict)));
                    assert_eq!(reason, Some(ExecutionFailure::Conflict));
                }
                _ => {
                    assert!(matches!(reason, Some(ExecutionFailure::RetryAt(at))
                        if at >= start + Duration::from_secs(10) && at <= SystemTime::now() + Duration::from_secs(10)));
                }
            }
            let next = q.claim("agent-a").await.unwrap().unwrap();
            assert_ne!(first.source_keys, next.source_keys, "{fault:?}");
        }
    }
}
