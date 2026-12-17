//! 投递成功时登记锚点，入站回复时按可信身份范围和通道反查。

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Anchor {
    pub scope: String,
    pub channel: String,
    pub anchor_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTarget {
    pub agent_id: String,
    pub session_id: String,
    pub call_id: Option<String>,
}

pub trait CorrelationReader {
    type Error;

    fn lookup(
        &self,
        anchor: &Anchor,
    ) -> impl Future<Output = Result<Option<ReplyTarget>, Self::Error>> + Send;
}

pub trait CorrelationWriter {
    type Error;

    fn register(
        &self,
        anchor: Anchor,
        target: ReplyTarget,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

#[cfg(test)]
mod tests;
