//! 统一迁移执行器（L2）。
//!
//! 职责：按文件名时间戳版本序执行 `migrations/` 下的 SQL；一文件一事务（PG 直连）或
//! 按幂等单语句拆分执行（Data API，无多语句事务）；校验和不可变（已执行版本的内容
//! 变更即报错，修正须新增文件）；启动锁（`pg_advisory_lock`）串行化并发启动；失败即停。
//!
//! 迁移脚本经 `include_str!` 内嵌进二进制，运行期不依赖文件系统。版本与校验和记录在
//! `public.schema_migrations`。执行器经 [`SqlSink`] 抽象 SQL 执行入口：生产用
//! [`DataApiClient`]（同步 `execute_sql`，原始 DDL 不经具名 Statement/列类型注册表），
//! 测试用内存替身验证版本序、幂等重跑、校验和不可变与失败即停。
//!
//! Data API 限制（待决，owner 王军/架构师）：`pg_advisory_lock` 是会话级锁，而 Data API
//! 每次 `execute_sql` 可能落在不同后端会话，故启动锁在 Data API 通道下退化为「尽力而为」；
//! 跨语句原子性同样不可得，建表脚本须用 `IF NOT EXISTS` 保证幂等可重入。PG 直连通道下
//! 启动锁与一文件一事务语义完整。

use super::data_api::{DataApiClient, DataApiError};
use crate::inbox::json::Json;
use std::fmt;

/// 启动锁键（固定常量，所有实例竞争同一把 advisory lock）。
const STARTUP_LOCK_KEY: i64 = 0x414f_415f_4d49_4752; // "AOA_MIGR"

/// 一条内嵌迁移：version 取文件名时间戳前缀，name 为完整文件名，sql 为脚本全文。
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: &'static str,
    pub name: &'static str,
    pub sql: &'static str,
}

/// 内嵌迁移清单，按文件名（时间戳前缀）升序——固定宽度时间戳的字典序即时间序。
pub fn embedded_migrations() -> Vec<Migration> {
    let mut migrations = vec![
        Migration {
            version: "20261218091000",
            name: "20261218091000_inbox_create_events.sql",
            sql: include_str!("migrations/20261218091000_inbox_create_events.sql"),
        },
        Migration {
            version: "20261218092000",
            name: "20261218092000_outbox_create_messages.sql",
            sql: include_str!("migrations/20261218092000_outbox_create_messages.sql"),
        },
        Migration {
            version: "20261218092500",
            name: "20261218092500_ledger_create.sql",
            sql: include_str!("migrations/20261218092500_ledger_create.sql"),
        },
    ];
    migrations.sort_by(|a, b| a.name.cmp(b.name));
    migrations
}

/// SQL 执行入口抽象：执行一条原始 SQL，返回行（JSON 单元格）与受影响行数。
pub trait SqlSink {
    type Error: fmt::Display;
    fn exec(&self, sql: &str) -> Result<ExecOutput, Self::Error>;
}

/// 一条 SQL 的执行结果。
#[derive(Debug, Clone, Default)]
pub struct ExecOutput {
    pub rows: Vec<Vec<Json>>,
    pub row_count: i64,
}

impl SqlSink for DataApiClient {
    type Error = DataApiError;

    fn exec(&self, sql: &str) -> Result<ExecOutput, Self::Error> {
        let response = self.execute_sql(sql)?;
        Ok(ExecOutput {
            rows: response.rows,
            row_count: response.row_count,
        })
    }
}

/// 引用透明委托：`&S` 与 `S` 同样可作执行入口（便于测试以共享替身构造执行器）。
impl<T: SqlSink + ?Sized> SqlSink for &T {
    type Error = T::Error;

    fn exec(&self, sql: &str) -> Result<ExecOutput, Self::Error> {
        (**self).exec(sql)
    }
}

/// 迁移执行报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    pub applied: Vec<String>,
    pub skipped: Vec<String>,
}

/// 迁移执行器错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateError<E> {
    /// 底层 SQL 执行失败（失败即停，携带原始错误文本）。
    Sql(String),
    /// 已执行版本的校验和与内嵌脚本不一致——迁移不可变，修正须新增文件。
    ChecksumMismatch {
        version: String,
        stored: String,
        actual: String,
    },
    /// 版本记录行结构异常。
    Protocol(String),
    _Sink(E),
}

impl<E: fmt::Display> fmt::Display for MigrateError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(message) => write!(f, "迁移 SQL 执行失败：{message}"),
            Self::ChecksumMismatch {
                version,
                stored,
                actual,
            } => write!(
                f,
                "迁移 {version} 校验和不可变冲突：已记录 {stored}，内嵌脚本 {actual}；修正须新增文件"
            ),
            Self::Protocol(message) => write!(f, "迁移版本记录异常：{message}"),
            Self::_Sink(error) => write!(f, "{error}"),
        }
    }
}

/// FNV-1a 64 位校验和（无依赖、跨构建稳定），以十六进制字符串记录。
pub fn checksum(sql: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sql.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 把 SQL 脚本拆分为单条语句（按顶层分号），尊重单引号字符串（`''` 转义）、
/// 美元引用（`$$...$$` / `$tag$...$tag$`）与 `--` 行注释。空语句丢弃。
/// Data API 无多语句事务，故逐条执行；建表脚本用 IF NOT EXISTS 保证幂等可重入。
pub fn split_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    let mut dollar_tag: Option<String> = None;
    while let Some(ch) = chars.next() {
        // 美元引用结束判定优先。
        if let Some(tag) = &dollar_tag {
            current.push(ch);
            if ch == '$' && current.ends_with(tag.as_str()) {
                dollar_tag = None;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push(chars.next().unwrap());
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        // 行注释：跳到行尾（保留文本，整条语句一起执行）。
        if ch == '-' && chars.peek() == Some(&'-') {
            current.push(ch);
            current.push(chars.next().unwrap());
            for next in chars.by_ref() {
                current.push(next);
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '\'' {
            in_single = true;
            current.push(ch);
            continue;
        }
        if ch == '$' {
            // 尝试读取美元引用标签 $tag$（tag 可为空）。
            let mut tag = String::from("$");
            let mut closed = false;
            while let Some(&next) = chars.peek() {
                if next == '$' {
                    tag.push(chars.next().unwrap());
                    closed = true;
                    break;
                }
                if next.is_alphanumeric() || next == '_' {
                    tag.push(chars.next().unwrap());
                } else {
                    break;
                }
            }
            if closed {
                dollar_tag = Some(tag.clone());
                current.push_str(&tag);
                continue;
            }
            // 非美元引用（如 positional $1）：原样保留已读字符。
            current.push_str(&tag);
            continue;
        }
        if ch == ';' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                statements.push(trimmed.to_owned());
            }
            current.clear();
            continue;
        }
        current.push(ch);
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_owned());
    }
    statements
}

/// 迁移执行器。`run` 同步执行全部待处理迁移，失败即停。
pub struct Migrator<S: SqlSink> {
    sink: S,
}

impl<S: SqlSink> Migrator<S> {
    pub fn new(sink: S) -> Self {
        Self { sink }
    }

    fn exec(&self, sql: &str) -> Result<ExecOutput, MigrateError<S::Error>> {
        self.sink
            .exec(sql)
            .map_err(|error| MigrateError::Sql(error.to_string()))
    }

    /// 执行全部内嵌迁移：启动锁 → 建版本表 → 逐版本校验/执行/记录 → 释放锁。
    pub fn run(&self) -> Result<MigrationReport, MigrateError<S::Error>> {
        let mut report = MigrationReport::default();
        // 启动锁（Data API 通道下退化，见模块文档）。
        self.exec(&format!("SELECT pg_advisory_lock({STARTUP_LOCK_KEY})"))?;
        let result = self.run_locked(&mut report);
        // 无论成败都尝试释放锁（释放失败不掩盖原始错误）。
        let _ = self.exec(&format!("SELECT pg_advisory_unlock({STARTUP_LOCK_KEY})"));
        result?;
        Ok(report)
    }

    fn run_locked(&self, report: &mut MigrationReport) -> Result<(), MigrateError<S::Error>> {
        self.exec(
            "CREATE TABLE IF NOT EXISTS public.schema_migrations (\
             version text PRIMARY KEY, \
             checksum text NOT NULL, \
             applied_at timestamptz NOT NULL DEFAULT now())",
        )?;
        for migration in embedded_migrations() {
            let actual = checksum(migration.sql);
            let output = self.exec(&format!(
                "SELECT checksum FROM public.schema_migrations WHERE version = '{}'",
                migration.version
            ))?;
            if let Some(row) = output.rows.first() {
                let stored = row
                    .first()
                    .and_then(Json::as_str)
                    .ok_or_else(|| MigrateError::Protocol("checksum 列缺失或非文本".into()))?
                    .to_owned();
                if stored != actual {
                    return Err(MigrateError::ChecksumMismatch {
                        version: migration.version.to_owned(),
                        stored,
                        actual,
                    });
                }
                report.skipped.push(migration.name.to_owned());
                continue;
            }
            // 未执行：逐条幂等执行后记录版本与校验和。
            for statement in split_statements(migration.sql) {
                self.exec(&statement)?;
            }
            self.exec(&format!(
                "INSERT INTO public.schema_migrations (version, checksum) VALUES ('{}', '{actual}')",
                migration.version
            ))?;
            report.applied.push(migration.name.to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// 内存 SQL 替身：记录执行过的语句，模拟 schema_migrations 版本表。
    #[derive(Default)]
    struct FakeSink {
        applied: RefCell<BTreeMap<String, String>>,
        executed: RefCell<Vec<String>>,
        fail_on: RefCell<Option<String>>,
    }

    impl FakeSink {
        fn seed(&self, version: &str, checksum: &str) {
            self.applied
                .borrow_mut()
                .insert(version.to_owned(), checksum.to_owned());
        }
        fn fail_when_contains(&self, needle: &str) {
            *self.fail_on.borrow_mut() = Some(needle.to_owned());
        }
        fn executed(&self) -> Vec<String> {
            self.executed.borrow().clone()
        }
    }

    impl SqlSink for FakeSink {
        type Error = String;
        fn exec(&self, sql: &str) -> Result<ExecOutput, Self::Error> {
            self.executed.borrow_mut().push(sql.to_owned());
            if let Some(needle) = self.fail_on.borrow().as_deref().filter(|n| sql.contains(n)) {
                return Err(format!("injected failure on: {needle}"));
            }
            if sql.starts_with("SELECT checksum FROM public.schema_migrations WHERE version = '") {
                let version = sql.split('\'').nth(1).unwrap_or_default().to_owned();
                let rows = self
                    .applied
                    .borrow()
                    .get(&version)
                    .map(|checksum| vec![vec![Json::String(checksum.clone())]])
                    .unwrap_or_default();
                return Ok(ExecOutput { rows, row_count: 0 });
            }
            if sql.starts_with("INSERT INTO public.schema_migrations (version, checksum) VALUES (")
            {
                let mut parts = sql.split('\'');
                let version = parts.nth(1).unwrap_or_default().to_owned();
                let checksum = parts.nth(1).unwrap_or_default().to_owned();
                self.applied.borrow_mut().insert(version, checksum);
                return Ok(ExecOutput {
                    rows: Vec::new(),
                    row_count: 1,
                });
            }
            Ok(ExecOutput::default())
        }
    }

    #[test]
    fn embedded_migrations_are_version_ordered() {
        let migrations = embedded_migrations();
        let versions: Vec<&str> = migrations.iter().map(|m| m.version).collect();
        assert_eq!(
            versions,
            vec!["20261218091000", "20261218092000", "20261218092500"]
        );
        for migration in &migrations {
            assert!(!migration.sql.trim().is_empty());
        }
    }

    #[test]
    fn checksum_is_stable_and_sensitive() {
        assert_eq!(checksum("abc"), checksum("abc"));
        assert_ne!(checksum("abc"), checksum("abd"));
        assert_eq!(checksum("abc").len(), 16);
    }

    #[test]
    fn split_respects_quotes_and_comments() {
        let sql = "-- 注释; 含分号\nCREATE TABLE t (a text); \
                   COMMENT ON TABLE t IS '含;分号与''引号';\nSELECT 1;";
        let statements = split_statements(sql);
        assert_eq!(statements.len(), 3);
        assert!(statements[0].contains("CREATE TABLE t"));
        assert!(statements[1].contains("含;分号与''引号"));
        assert_eq!(statements[2], "SELECT 1");
    }

    #[test]
    fn split_respects_dollar_quoting() {
        let sql = "DO $$ BEGIN PERFORM 1; END $$; SELECT 2;";
        let statements = split_statements(sql);
        assert_eq!(statements.len(), 2);
        assert!(statements[0].starts_with("DO $$"));
        assert_eq!(statements[1], "SELECT 2");
    }

    #[test]
    fn fresh_run_applies_all_in_order() {
        let sink = FakeSink::default();
        let report = Migrator::new(&sink).run().unwrap();
        assert_eq!(report.applied.len(), 3);
        assert!(report.skipped.is_empty());
        let executed = sink.executed();
        // 启动锁在最前，释放在最后。
        assert!(executed.first().unwrap().contains("pg_advisory_lock"));
        assert!(executed.last().unwrap().contains("pg_advisory_unlock"));
        // inbox 建表先于 outbox 先于 ledger。
        let inbox_pos = executed
            .iter()
            .position(|s| s.contains("inbox.inbox_events"))
            .unwrap();
        let ledger_pos = executed
            .iter()
            .position(|s| s.contains("outbox.ledger"))
            .unwrap();
        assert!(inbox_pos < ledger_pos);
    }

    #[test]
    fn rerun_skips_applied_versions() {
        let sink = FakeSink::default();
        Migrator::new(&sink).run().unwrap();
        let report = Migrator::new(&sink).run().unwrap();
        assert!(report.applied.is_empty());
        assert_eq!(report.skipped.len(), 3);
    }

    #[test]
    fn checksum_mismatch_is_immutable_error() {
        let sink = FakeSink::default();
        sink.seed("20261218091000", "deadbeefdeadbeef");
        let error = Migrator::new(&sink).run().unwrap_err();
        assert!(
            matches!(error, MigrateError::ChecksumMismatch { version, .. } if version == "20261218091000")
        );
    }

    #[test]
    fn failure_stops_and_does_not_record_version() {
        let sink = FakeSink::default();
        // 在 outbox 建表处注入失败：inbox 已记录，outbox/ledger 未记录。
        sink.fail_when_contains("outbox.outbox_messages");
        let error = Migrator::new(&sink).run();
        assert!(error.is_err());
        assert!(sink.applied.borrow().contains_key("20261218091000"));
        assert!(!sink.applied.borrow().contains_key("20261218092000"));
        assert!(!sink.applied.borrow().contains_key("20261218092500"));
    }
}
