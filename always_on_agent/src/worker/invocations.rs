//! 一轮执行的调用端接口，传输协议和流式帧转换由调用客户端处理。

use crate::inbox::Event;

#[derive(Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Final {
        session_id: String,
        output: Vec<u8>,
    },
    Question {
        session_id: String,
        call_id: String,
        question: Vec<u8>,
    },
    Silent {
        session_id: String,
    },
}

pub trait InvokeAgent {
    type Error;

    fn invoke(
        &self,
        events: &[Event],
    ) -> impl Future<Output = Result<RunOutcome, Self::Error>> + Send;
}
