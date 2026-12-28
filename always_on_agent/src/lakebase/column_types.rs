//! Data API 结果列类型声明与还原（解决 Q9/Q10 类型缺口）。
//!
//! Data API `execute` 响应只返回列名与 JSON 值数组、**不返回列类型**，无法直接把
//! 单元格还原为 [`Value`] 的 `TimestampMicros` / `Json` / `BigInt` 等强类型。本模块以
//! **按语句名声明的结果列类型清单**补齐这一缺口：每个 store SQL 的 `SELECT` /
//! `RETURNING` 列序在此登记对应 [`ColType`]，[`super::data_api`] 执行后据此把 JSON
//! 单元格还原为 typed [`Value`]。`Statement` 签名不变（新增能力入新文件）。
//!
//! FakeDb 仍直接产 typed `Value`，可忽略本注册表；但其列序/语义须与登记一致。
//! 未登记的语句名经 `query` 还原时报 Protocol 错（store 操作均已登记）。

use super::sql::Value;
use super::time::{micros_since_epoch, parse_rfc3339};
use crate::inbox::json::Json;

/// 结果列的逻辑类型（与 [`Value`] 变体对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColType {
    Null,
    Bool,
    Int,
    BigInt,
    Text,
    Json,
    /// ISO8601/RFC3339 字符串 → 微秒时间戳。
    Timestamp,
    BigIntArray,
    TextArray,
}

/// 按语句名查询结果列类型清单（`SELECT` / `RETURNING` 的列序）。
/// 写语句（无 `RETURNING`）走 `execute` 取影响行数，不需登记。
pub fn result_column_types(statement_name: &str) -> Option<&'static [ColType]> {
    Some(match statement_name {
        // ---- Inbox ----
        "inbox.insert_event" => &[ColType::BigInt],
        "inbox.select_event_by_key" => &[ColType::BigInt, ColType::Json],
        "inbox.select_approval_decision" => &[ColType::Json],
        "inbox.select_active_lease" => &[ColType::Int],
        "inbox.select_pending" => &[ColType::BigInt, ColType::Text, ColType::Text, ColType::Json],
        "inbox.select_settlement" => &[ColType::BigInt, ColType::Text, ColType::Text],
        "inbox.select_event_ids_by_lease" => &[ColType::BigInt],
        "inbox.select_replay_state" => &[ColType::Text, ColType::Int, ColType::Int],
        "inbox.select_events_by_id" => &[
            ColType::BigInt,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Json,
            ColType::Json,
            ColType::Timestamp,
            ColType::Json,
        ],
        "inbox.list_events" => &[
            ColType::BigInt,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Int,
            ColType::Timestamp,
        ],
        // ---- Outbox ----
        "outbox.insert_message" => &[ColType::BigInt],
        "outbox.claim_candidates" => &[
            ColType::BigInt,
            ColType::Text,
            ColType::Int,
            ColType::Timestamp,
        ],
        "outbox.lease_message" => &[
            ColType::BigInt,
            ColType::Text,
            ColType::Text,
            ColType::Json,
            ColType::Json,
        ],
        "outbox.select_attempt" => &[ColType::Int],
        "outbox.select_updated_at" => &[ColType::Timestamp],
        "outbox.select_for_ledger" => &[ColType::Int, ColType::Text],
        "outbox.select_by_outbox_id_full" => &[
            ColType::BigInt,
            ColType::Text,
            ColType::Text,
            ColType::Json,
            ColType::Json,
        ],
        // ---- Ledger ----
        "ledger.claim_candidates" => &[ColType::Text, ColType::BigInt],
        "ledger.lease" => &[ColType::BigInt],
        "ledger.exists_maybe_sent" => &[ColType::Int],
        // ---- Notification ----
        "notification.session_exists" => &[ColType::Int],
        "notification.lock_agent" => &[ColType::Null],
        "notification.count_recent" => &[ColType::BigInt],
        _ => return None,
    })
}

/// 把一行 JSON 单元格按声明列类型还原为 typed [`Value`] 行。
/// 列数与声明不符报字符串错（由调用方映射为 Protocol）。
pub fn restore_rows(rows: &[Vec<Json>], types: &[ColType]) -> Result<Vec<super::sql::Row>, String> {
    rows.iter()
        .map(|cells| {
            if cells.len() != types.len() {
                return Err(format!(
                    "result row has {} cells but {} column types declared",
                    cells.len(),
                    types.len()
                ));
            }
            let values = cells
                .iter()
                .zip(types.iter())
                .map(|(cell, ty)| restore_cell(cell, *ty))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(super::sql::Row(values))
        })
        .collect()
}

/// 把单个 JSON 单元格按声明类型还原为 [`Value`]。`Json::Null` 一律还原为 `Value::Null`。
pub fn restore_cell(cell: &Json, ty: ColType) -> Result<Value, String> {
    if matches!(cell, Json::Null) {
        return Ok(Value::Null);
    }
    match ty {
        ColType::Null => Ok(Value::Null),
        ColType::Bool => match cell {
            Json::Bool(flag) => Ok(Value::Bool(*flag)),
            _ => Err("expected boolean cell".to_owned()),
        },
        ColType::Int => match cell {
            Json::Number(raw) => raw
                .parse::<i32>()
                .map(Value::Int)
                .map_err(|_| format!("integer out of i32 range: {raw}")),
            _ => Err("expected numeric cell for Int".to_owned()),
        },
        ColType::BigInt => match cell {
            Json::Number(raw) => raw
                .parse::<i64>()
                .map(Value::BigInt)
                .map_err(|_| format!("integer out of i64 range: {raw}")),
            _ => Err("expected numeric cell for BigInt".to_owned()),
        },
        ColType::Text => match cell {
            Json::String(text) => Ok(Value::Text(text.clone())),
            _ => Err("expected string cell for Text".to_owned()),
        },
        ColType::Json => Ok(Value::Json(cell.canonical())),
        ColType::Timestamp => match cell {
            Json::String(text) => parse_rfc3339(text)
                .map(|time| Value::TimestampMicros(micros_since_epoch(time)))
                .ok_or_else(|| format!("invalid timestamp string: {text}")),
            Json::Number(raw) => raw
                .parse::<i64>()
                .map(Value::TimestampMicros)
                .map_err(|_| format!("invalid timestamp micros: {raw}")),
            _ => Err("expected timestamp string cell".to_owned()),
        },
        ColType::BigIntArray => match cell {
            Json::Array(items) => items
                .iter()
                .map(|item| match item {
                    Json::Number(raw) => raw
                        .parse::<i64>()
                        .map_err(|_| format!("bigint array item out of range: {raw}")),
                    _ => Err("bigint array item is not numeric".to_owned()),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::BigIntArray),
            _ => Err("expected array cell for BigIntArray".to_owned()),
        },
        ColType::TextArray => match cell {
            Json::Array(items) => items
                .iter()
                .map(|item| match item {
                    Json::String(text) => Ok(text.clone()),
                    _ => Err("text array item is not a string".to_owned()),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::TextArray),
            _ => Err("expected array cell for TextArray".to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_cell_restores_null_for_any_type() {
        for ty in [
            ColType::Int,
            ColType::BigInt,
            ColType::Text,
            ColType::Json,
            ColType::Timestamp,
        ] {
            assert_eq!(restore_cell(&Json::Null, ty).unwrap(), Value::Null);
        }
    }

    #[test]
    fn restores_scalar_types() {
        assert_eq!(
            restore_cell(&Json::Bool(true), ColType::Bool).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            restore_cell(&Json::Number("42".into()), ColType::Int).unwrap(),
            Value::Int(42)
        );
        assert_eq!(
            restore_cell(&Json::Number("9000000000".into()), ColType::BigInt).unwrap(),
            Value::BigInt(9_000_000_000)
        );
        assert_eq!(
            restore_cell(&Json::String("hi".into()), ColType::Text).unwrap(),
            Value::text("hi")
        );
    }

    #[test]
    fn restores_json_and_timestamp() {
        let object = Json::parse(br#"{"k":1}"#).unwrap();
        assert_eq!(
            restore_cell(&object, ColType::Json).unwrap(),
            Value::Json(br#"{"k":1}"#.to_vec())
        );
        let ts = Json::String("2026-12-21T01:20:00Z".into());
        let restored = restore_cell(&ts, ColType::Timestamp).unwrap();
        assert_eq!(
            restored,
            Value::TimestampMicros(micros_since_epoch(
                parse_rfc3339("2026-12-21T01:20:00Z").unwrap()
            ))
        );
    }

    #[test]
    fn restores_arrays() {
        let big = Json::Array(vec![Json::Number("1".into()), Json::Number("2".into())]);
        assert_eq!(
            restore_cell(&big, ColType::BigIntArray).unwrap(),
            Value::BigIntArray(vec![1, 2])
        );
        let text = Json::Array(vec![Json::String("a".into()), Json::String("b".into())]);
        assert_eq!(
            restore_cell(&text, ColType::TextArray).unwrap(),
            Value::TextArray(vec!["a".into(), "b".into()])
        );
    }

    #[test]
    fn registry_covers_inbox_statements() {
        assert_eq!(
            result_column_types("inbox.insert_event"),
            Some(&[ColType::BigInt][..])
        );
        assert!(result_column_types("inbox.select_events_by_id").is_some());
        assert_eq!(
            result_column_types("inbox.select_settlement"),
            Some(&[ColType::BigInt, ColType::Text, ColType::Text][..])
        );
        assert_eq!(
            result_column_types("inbox.select_replay_state"),
            Some(&[ColType::Text, ColType::Int, ColType::Int][..])
        );
        assert!(result_column_types("unknown.statement").is_none());
    }

    #[test]
    fn registry_covers_outbox_and_ledger_statements() {
        assert_eq!(
            result_column_types("outbox.insert_message"),
            Some(&[ColType::BigInt][..])
        );
        assert!(result_column_types("outbox.lease_message").is_some());
        assert!(result_column_types("outbox.select_by_outbox_id_full").is_some());
        assert!(result_column_types("ledger.claim_candidates").is_some());
        assert!(result_column_types("ledger.lease").is_some());
    }

    #[test]
    fn restore_rows_checks_column_count() {
        let rows = vec![vec![Json::Number("1".into())]];
        assert!(restore_rows(&rows, &[ColType::BigInt]).is_ok());
        assert!(restore_rows(&rows, &[ColType::BigInt, ColType::Text]).is_err());
    }
}
