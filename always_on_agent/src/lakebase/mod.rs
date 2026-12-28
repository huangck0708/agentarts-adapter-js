//! LakeBase 连接与短事务。迁移脚本集中在本模块的 migrations/，业务读写由各模块维护。

pub mod sql;
pub mod time;

pub mod column_types;
pub mod config;
pub mod credential;
pub mod data_api;
pub mod iam_token;
pub mod migrate;
pub mod sign;

#[cfg(test)]
pub mod fake;

pub use sql::{Row, SqlTransaction, Statement, Value};
pub use time::{Clock, SystemClock};

pub trait Transaction: Send + Sized {
    type Error;

    fn commit(self) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn rollback(self) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub trait LakeBase {
    type Error;
    type Tx: Transaction<Error = Self::Error>;

    fn begin(&self) -> impl Future<Output = Result<Self::Tx, Self::Error>> + Send;
}

#[cfg(test)]
mod tests;
