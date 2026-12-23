//! SQL 执行缝（增量兼容；既有 `Transaction` / `LakeBase` 签名不变）。
//!
//! 数据面读写经 PostgreSQL 直连上的参数化语句完成：业务模块只产出 [`Statement`]
//! 值（PostgreSQL 方言、`$n` 绑定参数），由 LakeBase 连接实现在事务内执行。
//! `name` 是语句的稳定标识，用于日志、指标与测试替身的语义路由；生产执行器只
//! 消费 `sql` 与 `params`。
//!
//! 行结果按语句显式列清单的顺序按位返回（实现不得依赖 `RETURNING *` 的不确定
//! 列序）；取值经 [`Row`] 的类型化访问器读取。

use super::Transaction;
use std::time::SystemTime;

/// 绑定参数值。时间一律以 UTC 微秒整数传递，由执行器转换为 `timestamptz`。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Text(String),
    /// UTF-8 JSON 字节，按 JSONB 存储。
    Json(Vec<u8>),
    /// 自 UNIX 纪元起的有符号微秒数。
    TimestampMicros(i64),
    BigIntArray(Vec<i64>),
    TextArray(Vec<String>),
}

impl Value {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    pub fn json(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Json(bytes.into())
    }

    pub fn timestamp(value: SystemTime) -> Self {
        Self::TimestampMicros(super::time::micros_since_epoch(value))
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::SmallInt(value) => Some(i64::from(*value)),
            Self::Int(value) => Some(i64::from(*value)),
            Self::BigInt(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_json(&self) -> Option<&[u8]> {
        match self {
            Self::Json(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn as_timestamp(&self) -> Option<SystemTime> {
        match self {
            Self::TimestampMicros(micros) => Some(super::time::from_micros(*micros)),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// 一个结果行，按语句列清单排序。
#[derive(Debug, Clone, PartialEq)]
pub struct Row(pub Vec<Value>);

impl Row {
    pub fn get(&self, index: usize) -> Option<&Value> {
        self.0.get(index)
    }

    pub fn text(&self, index: usize) -> Option<&str> {
        self.get(index).and_then(Value::as_text)
    }

    pub fn int(&self, index: usize) -> Option<i64> {
        self.get(index).and_then(Value::as_int)
    }

    pub fn json(&self, index: usize) -> Option<&[u8]> {
        self.get(index).and_then(Value::as_json)
    }

    pub fn timestamp(&self, index: usize) -> Option<SystemTime> {
        self.get(index).and_then(Value::as_timestamp)
    }

    pub fn is_null(&self, index: usize) -> bool {
        self.get(index).map(Value::is_null).unwrap_or(true)
    }
}

/// 参数化 SQL 语句。
#[derive(Debug, Clone)]
pub struct Statement {
    /// 稳定标识（用于日志 / 指标 / 测试替身路由）。
    pub name: &'static str,
    /// PostgreSQL 方言 SQL，带 `$n` 绑定参数。
    pub sql: &'static str,
    pub params: Vec<Value>,
}

impl Statement {
    pub fn new(name: &'static str, sql: &'static str, params: Vec<Value>) -> Self {
        Self { name, sql, params }
    }
}

/// 事务内的 SQL 执行。`Transaction` 的兼容子 trait：既有事务类型不受影响；
/// 来自 LakeBase 连接的事务对象额外实现本 trait 以承载 Inbox / Outbox 存储。
pub trait SqlTransaction: Transaction {
    /// 执行写语句并返回受影响行数。条件更新的受影响行数是围栏判定的依据。
    fn execute(
        &mut self,
        statement: Statement,
    ) -> impl Future<Output = Result<u64, Self::Error>> + Send;

    /// 执行查询或带 `RETURNING` 的写语句，按显式列清单顺序返回行。
    fn query(
        &mut self,
        statement: Statement,
    ) -> impl Future<Output = Result<Vec<Row>, Self::Error>> + Send;
}
