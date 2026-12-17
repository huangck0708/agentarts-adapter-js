use super::Transaction;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

struct FailingCommit;

impl Transaction for FailingCommit {
    type Error = &'static str;

    async fn commit(self) -> Result<(), Self::Error> {
        Err("commit failed")
    }

    async fn rollback(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[test]
fn callers_can_observe_commit_failure() {
    let mut cx = Context::from_waker(Waker::noop());
    let result = pin!(FailingCommit.commit()).poll(&mut cx);
    assert_eq!(result, Poll::Ready(Err("commit failed")));
}
