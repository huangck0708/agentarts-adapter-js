use super::{ApiHandler, EnqueueResult};
use std::pin::pin;
use std::task::{Context, Poll, Waker};

// 用最小处理器验证调用方能区分重投和持久化失败。
struct StubHandler;

impl ApiHandler for StubHandler {
    type Request = Result<EnqueueResult, &'static str>;
    type Error = &'static str;

    async fn handle(&self, request: Self::Request) -> Result<EnqueueResult, Self::Error> {
        request
    }
}

#[test]
fn duplicate_ack_is_distinct_from_storage_failure() {
    let mut cx = Context::from_waker(Waker::noop());
    for result in [
        Ok(EnqueueResult::Accepted),
        Ok(EnqueueResult::Duplicate),
        Err("storage"),
    ] {
        let response = pin!(StubHandler.handle(result)).poll(&mut cx);
        assert_eq!(response, Poll::Ready(result));
    }
}
