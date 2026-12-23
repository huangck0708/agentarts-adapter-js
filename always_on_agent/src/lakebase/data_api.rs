//! LakeBase Data API 通道（华为云 Serverless LakeBase `POST .../execute`）。
//!
//! 定位（设计 §2.4/§2.5.2/§7，决策 D11）：Data API 承载 **DDL / 巡检 / 对账 /
//! 迁移降级**，**不承载事务数据面**——数据面读写仍走 PG 直连（真事务 + 参数化）。
//! 原因：Data API 响应只返回列名与值数组、**不返回列类型**，无法把单元格忠实还原为
//! [`Value`] 的 `TimestampMicros` / `Json` / `BigIntArray` 等类型（待决 Q9/Q10）。
//!
//! 因此本模块的 [`DataApiLakeBase`] 是**运维/DDL 通道**，语义上有两条硬限制：
//! 1. **无事务原子性**：每条语句即时自动提交执行；`commit` 为空操作，`rollback`
//!    **不可撤销**已执行语句（§7 迁移降级口径：拆幂等单语句逐条 execute）。调用方
//!    必须使用幂等语句，不得依赖回滚。
//! 2. **行类型为尽力重建**：[`DataApiTx::query`] 按 JSON 形态启发式映射单元格
//!    （整数→BigInt、字符串→Text、对象/数组→Json、时间戳退回 Text），**不得**把本
//!    类型接入 Inbox/Outbox 事务存储（那些消费方依赖类型化访问器）。
//!
//! 请求签名见 [`super::sign`]（V11-HMAC-SHA256，与 agentarts-sdk 数据面签名器逐字节
//! 对拍；不签名 body/query，payload 恒为 UNSIGNED-PAYLOAD）；凭据见
//! [`super::credential`]（逐请求解析、不缓存）。

use super::config::{ConfigError, DataApiConfig, split_url};
use super::credential::{CredentialError, CredentialProvider};
use super::sign::{SignRequest, format_sdk_date, sign};
use super::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use crate::inbox::json::{Json, write_json_string};
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

/// Data API 单条 SQL 长度上限（字符数，契约 1~10000）。
pub const MAX_SQL_CHARS: usize = 10000;

/// Data API 通道错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataApiError {
    Config(String),
    Credential(String),
    /// SQL 字符数越界（0 或 > 10000）。
    SqlLength(usize),
    /// 参数内联渲染失败。
    Render(String),
    /// 传输层失败（连接 / TLS / 超时）。
    Transport(String),
    /// 非 2xx 响应。
    Http {
        status: u16,
        body: String,
    },
    /// 响应体不符合契约。
    Protocol(String),
}

impl fmt::Display for DataApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(detail) => write!(f, "Data API configuration error: {detail}"),
            Self::Credential(detail) => write!(f, "Data API credential error: {detail}"),
            Self::SqlLength(len) => {
                write!(
                    f,
                    "SQL length {len} out of range 1~{MAX_SQL_CHARS} characters"
                )
            }
            Self::Render(detail) => write!(f, "cannot inline SQL parameters: {detail}"),
            Self::Transport(detail) => write!(f, "Data API transport failure: {detail}"),
            Self::Http { status, body } => write!(f, "Data API HTTP {status}: {body}"),
            Self::Protocol(detail) => write!(f, "malformed Data API response: {detail}"),
        }
    }
}

impl std::error::Error for DataApiError {}

impl From<CredentialError> for DataApiError {
    fn from(error: CredentialError) -> Self {
        Self::Credential(error.to_string())
    }
}

impl From<ConfigError> for DataApiError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error.to_string())
    }
}

/// 一次 execute 的契约响应。
#[derive(Debug, Clone, PartialEq)]
pub struct ExecuteResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Json>>,
    pub row_count: i64,
    pub is_select: bool,
    pub execute_time_ms: i64,
}

/// HTTP 响应（传输层抽象，便于无网络测试）。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// 传输缝：发送一个已签名的 POST。失败以字符串描述（映射为 [`DataApiError::Transport`]）。
pub trait HttpTransport: Send + Sync {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<HttpResponse, String>;
}

/// 基于 `ureq`（rustls）的真实传输。仅在 `http` feature 下编译。
#[cfg(feature = "http")]
pub struct UreqTransport {
    agent: ureq::Agent,
}

#[cfg(feature = "http")]
impl UreqTransport {
    pub fn new(timeout: std::time::Duration) -> Self {
        Self {
            agent: ureq::AgentBuilder::new().timeout(timeout).build(),
        }
    }
}

#[cfg(feature = "http")]
impl Default for UreqTransport {
    fn default() -> Self {
        Self::new(std::time::Duration::from_secs(30))
    }
}

#[cfg(feature = "http")]
impl HttpTransport for UreqTransport {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<HttpResponse, String> {
        let mut request = self.agent.post(url);
        for (key, value) in headers {
            request = request.set(key, value);
        }
        match request.send_bytes(body) {
            Ok(response) => {
                let status = response.status();
                let body = response.into_string().map_err(|error| error.to_string())?;
                Ok(HttpResponse { status, body })
            }
            Err(ureq::Error::Status(status, response)) => {
                let body = response.into_string().unwrap_or_default();
                Ok(HttpResponse { status, body })
            }
            Err(ureq::Error::Transport(error)) => Err(error.to_string()),
        }
    }
}

/// Data API 客户端：签名并执行 SQL。凭据逐请求解析、不缓存。
pub struct DataApiClient {
    config: DataApiConfig,
    credentials: Arc<dyn CredentialProvider>,
    transport: Arc<dyn HttpTransport>,
}

impl DataApiClient {
    /// 以真实传输构造（需 `http` feature）。
    #[cfg(feature = "http")]
    pub fn new(config: DataApiConfig, credentials: Arc<dyn CredentialProvider>) -> Self {
        Self::with_transport(config, credentials, Arc::new(UreqTransport::default()))
    }

    /// 以指定传输构造（测试注入）。
    pub fn with_transport(
        config: DataApiConfig,
        credentials: Arc<dyn CredentialProvider>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            config,
            credentials,
            transport,
        }
    }

    pub fn config(&self) -> &DataApiConfig {
        &self.config
    }

    /// 执行一条 SQL（无绑定参数，直接内联于语句文本）。
    pub fn execute_sql(&self, sql: &str) -> Result<ExecuteResponse, DataApiError> {
        let len = sql.chars().count();
        if len == 0 || len > MAX_SQL_CHARS {
            return Err(DataApiError::SqlLength(len));
        }
        let mut body = Vec::new();
        body.extend_from_slice(b"{\"sql\":");
        write_json_string(&mut body, sql);
        body.push(b'}');

        let credential = self.credentials.resolve()?;
        if self.config.region.trim().is_empty() {
            return Err(DataApiError::Config(
                "V11 signing requires a region; set ALWAYS_ON_AGENT_LAKEBASE_REGION (or HUAWEICLOUD_SDK_REGION)".to_owned(),
            ));
        }
        let url = self.config.execute_url();
        let (host, path) = split_url(&url)
            .ok_or_else(|| DataApiError::Config(format!("invalid execute URL: {url}")))?;
        let sdk_date = format_sdk_date(SystemTime::now());
        let mut extra_headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        if let Some(token) = &credential.security_token {
            extra_headers.push(("X-Security-Token".to_owned(), token.clone()));
        }
        let signed = sign(&SignRequest {
            method: "POST",
            host: &host,
            path: &path,
            region: &self.config.region,
            extra_headers: &extra_headers,
            access_key: &credential.access_key,
            secret_key: &credential.secret_key,
            sdk_date: &sdk_date,
        });

        let response = self
            .transport
            .post(&url, &signed.headers, &body)
            .map_err(DataApiError::Transport)?;
        if !(200..300).contains(&response.status) {
            return Err(DataApiError::Http {
                status: response.status,
                body: response.body,
            });
        }
        parse_response(&response.body)
    }

    /// 把参数化 [`Statement`] 内联渲染后执行（运维/DDL 通道；数据面请用 PG 直连绑定参数）。
    pub fn execute_statement(
        &self,
        statement: &Statement,
    ) -> Result<ExecuteResponse, DataApiError> {
        let sql = render_sql(statement)?;
        self.execute_sql(&sql)
    }
}

/// 把 `$n` 绑定参数内联为 PostgreSQL 字面量。仅在单引号字符串之外替换 `$n`；
/// 美元引用（`$$...$$` / `$tag$...$tag$`）的 `$` 后非数字，不会被误替换。
/// 注意：美元引用体内若出现 `$n` 字面量会被误替换——运维通道请避免此写法。
pub fn render_sql(statement: &Statement) -> Result<String, DataApiError> {
    let chars: Vec<char> = statement.sql.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    let mut in_string = false;
    while index < chars.len() {
        let ch = chars[index];
        if in_string {
            out.push(ch);
            if ch == '\'' {
                if index + 1 < chars.len() && chars[index + 1] == '\'' {
                    out.push('\'');
                    index += 2;
                    continue;
                }
                in_string = false;
            }
            index += 1;
            continue;
        }
        if ch == '\'' {
            in_string = true;
            out.push(ch);
            index += 1;
            continue;
        }
        if ch == '$' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit() {
            let mut cursor = index + 1;
            let mut number = 0_usize;
            while cursor < chars.len() && chars[cursor].is_ascii_digit() {
                number = number * 10 + (chars[cursor] as usize - '0' as usize);
                cursor += 1;
            }
            if number == 0 || number > statement.params.len() {
                return Err(DataApiError::Render(format!(
                    "bind parameter ${number} out of range (have {})",
                    statement.params.len()
                )));
            }
            out.push_str(&render_value(&statement.params[number - 1])?);
            index = cursor;
            continue;
        }
        out.push(ch);
        index += 1;
    }
    Ok(out)
}

fn render_value(value: &Value) -> Result<String, DataApiError> {
    Ok(match value {
        Value::Null => "NULL".to_owned(),
        Value::Bool(true) => "TRUE".to_owned(),
        Value::Bool(false) => "FALSE".to_owned(),
        Value::SmallInt(number) => number.to_string(),
        Value::Int(number) => number.to_string(),
        Value::BigInt(number) => number.to_string(),
        Value::Text(text) => quote_literal(text),
        Value::Json(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| DataApiError::Render("JSON value is not valid UTF-8".to_owned()))?;
            format!("{}::jsonb", quote_literal(text))
        }
        Value::TimestampMicros(micros) => {
            format!("to_timestamp({micros}::double precision / 1000000)")
        }
        Value::BigIntArray(items) => {
            if items.is_empty() {
                "ARRAY[]::bigint[]".to_owned()
            } else {
                let joined = items
                    .iter()
                    .map(|item| item.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                format!("ARRAY[{joined}]::bigint[]")
            }
        }
        Value::TextArray(items) => {
            if items.is_empty() {
                "ARRAY[]::text[]".to_owned()
            } else {
                let joined = items
                    .iter()
                    .map(|item| quote_literal(item))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("ARRAY[{joined}]::text[]")
            }
        }
    })
}

fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn parse_response(body: &str) -> Result<ExecuteResponse, DataApiError> {
    let value =
        Json::parse(body.as_bytes()).map_err(|error| DataApiError::Protocol(error.to_string()))?;
    let columns = value
        .get("columns")
        .and_then(|json| match json {
            Json::Array(items) => Some(items),
            _ => None,
        })
        .ok_or_else(|| DataApiError::Protocol("missing columns array".to_owned()))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| DataApiError::Protocol("column name is not a string".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let rows = value
        .get("rows")
        .and_then(|json| match json {
            Json::Array(items) => Some(items),
            _ => None,
        })
        .ok_or_else(|| DataApiError::Protocol("missing rows array".to_owned()))?
        .iter()
        .map(|row| match row {
            Json::Array(cells) => Ok(cells.clone()),
            _ => Err(DataApiError::Protocol("row is not an array".to_owned())),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let row_count = number_field(&value, "row_count")
        .ok_or_else(|| DataApiError::Protocol("missing row_count".to_owned()))?;
    let is_select = match value.get("is_select") {
        Some(Json::Bool(flag)) => *flag,
        _ => return Err(DataApiError::Protocol("missing is_select".to_owned())),
    };
    let execute_time_ms = number_field(&value, "execute_time").unwrap_or(0);
    Ok(ExecuteResponse {
        columns,
        rows,
        row_count,
        is_select,
        execute_time_ms,
    })
}

fn number_field(value: &Json, key: &str) -> Option<i64> {
    match value.get(key)? {
        Json::Number(raw) => raw.parse::<i64>().ok(),
        _ => None,
    }
}

/// 运维 / DDL / 迁移降级通道的 [`LakeBase`] 实现。
///
/// **不要**把本类型接入 Inbox/Outbox 事务存储：无事务原子性、`rollback` 不可撤销、
/// 行类型为尽力重建（见模块文档）。事务数据面走 PG 直连（D11）。
pub struct DataApiLakeBase {
    client: Arc<DataApiClient>,
}

impl DataApiLakeBase {
    pub fn new(client: Arc<DataApiClient>) -> Self {
        Self { client }
    }

    /// 从环境变量构造（endpoint/workspace/lakebase + 凭据链 env→profile→元数据委托；需 `http` feature）。
    #[cfg(feature = "http")]
    pub fn from_env() -> Result<Self, DataApiError> {
        let config = DataApiConfig::from_env()?;
        let credentials = super::credential::CredentialProviderChain::default_chain();
        let client = DataApiClient::new(config, Arc::new(credentials));
        Ok(Self::new(Arc::new(client)))
    }

    pub fn client(&self) -> &DataApiClient {
        &self.client
    }
}

impl LakeBase for DataApiLakeBase {
    type Error = DataApiError;
    type Tx = DataApiTx;

    fn begin(&self) -> impl Future<Output = Result<Self::Tx, Self::Error>> + Send {
        let client = self.client.clone();
        async move { Ok(DataApiTx { client }) }
    }
}

/// 运维通道事务对象：语句即时执行，`commit`/`rollback` 为空操作（无原子性）。
pub struct DataApiTx {
    client: Arc<DataApiClient>,
}

impl Transaction for DataApiTx {
    type Error = DataApiError;

    async fn commit(self) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn rollback(self) -> Result<(), Self::Error> {
        // 已执行语句不可撤销；调用方须使用幂等语句（§7 迁移降级口径）。
        Ok(())
    }
}

impl SqlTransaction for DataApiTx {
    async fn execute(&mut self, statement: Statement) -> Result<u64, Self::Error> {
        let response = self.client.execute_statement(&statement)?;
        Ok(response.row_count.max(0) as u64)
    }

    async fn query(&mut self, statement: Statement) -> Result<Vec<Row>, Self::Error> {
        let response = self.client.execute_statement(&statement)?;
        Ok(response
            .rows
            .iter()
            .map(|cells| Row(cells.iter().map(cell_to_value).collect()))
            .collect())
    }
}

/// 尽力把 JSON 单元格映射回 [`Value`]（Data API 不返回列类型，见模块文档）。
fn cell_to_value(cell: &Json) -> Value {
    match cell {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(*flag),
        Json::Number(raw) => match raw.parse::<i64>() {
            Ok(number) => Value::BigInt(number),
            Err(_) => Value::Text(raw.clone()),
        },
        Json::String(text) => Value::Text(text.clone()),
        Json::Array(_) | Json::Object(_) => Value::Json(cell.canonical()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lakebase::credential::{Credential, StaticCredentialProvider};
    use std::sync::Mutex;

    const WS: &str = "0123456789abcdef0123456789abcdef";
    const LB: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn config() -> DataApiConfig {
        DataApiConfig::new("https://lakebase.cn-north-4.myhuaweicloud.com", WS, LB).unwrap()
    }

    fn credential() -> Arc<dyn CredentialProvider> {
        Arc::new(StaticCredentialProvider(Credential {
            access_key: "AKTESTEXAMPLE".into(),
            secret_key: "SKTESTEXAMPLEsecret".into(),
            security_token: None,
        }))
    }

    type Captured = (String, Vec<(String, String)>, Vec<u8>);

    struct FakeTransport {
        response: Result<HttpResponse, String>,
        captured: Mutex<Option<Captured>>,
    }

    impl FakeTransport {
        fn ok(body: &str) -> Arc<Self> {
            Arc::new(Self {
                response: Ok(HttpResponse {
                    status: 200,
                    body: body.to_owned(),
                }),
                captured: Mutex::new(None),
            })
        }
    }

    impl HttpTransport for FakeTransport {
        fn post(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &[u8],
        ) -> Result<HttpResponse, String> {
            *self.captured.lock().unwrap() =
                Some((url.to_owned(), headers.to_vec(), body.to_vec()));
            self.response.clone()
        }
    }

    fn client(transport: Arc<dyn HttpTransport>) -> DataApiClient {
        DataApiClient::with_transport(config(), credential(), transport)
    }

    #[test]
    fn execute_sql_signs_and_parses() {
        let transport = FakeTransport::ok(
            r#"{"columns":["a"],"rows":[[1]],"row_count":1,"is_select":true,"execute_time":5}"#,
        );
        let api = client(transport.clone());
        let response = api.execute_sql("SELECT 1").unwrap();
        assert_eq!(response.columns, vec!["a".to_owned()]);
        assert_eq!(response.row_count, 1);
        assert!(response.is_select);
        assert_eq!(response.execute_time_ms, 5);
        assert_eq!(response.rows.len(), 1);

        let (url, headers, body) = transport.captured.lock().unwrap().clone().unwrap();
        assert_eq!(url, config().execute_url());
        assert_eq!(body, br#"{"sql":"SELECT 1"}"#);
        let authorization = headers
            .iter()
            .find(|(key, _)| key == "Authorization")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(authorization.starts_with("V11-HMAC-SHA256 Credential=AKTESTEXAMPLE/"));
        assert!(authorization.contains("/cn-north-4/apic,"));
        assert!(headers.iter().any(|(key, _)| key == "x-sdk-date"));
        assert!(
            headers
                .iter()
                .any(|(key, value)| key == "x-sdk-content-sha256" && value == "UNSIGNED-PAYLOAD")
        );
    }

    #[test]
    fn security_token_is_signed_header() {
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":0,"is_select":false}"#);
        let credentials = Arc::new(StaticCredentialProvider(Credential {
            access_key: "ak".into(),
            secret_key: "sk".into(),
            security_token: Some("STS-TOKEN-abc".into()),
        }));
        let api = DataApiClient::with_transport(config(), credentials, transport.clone());
        api.execute_sql("SELECT 1").unwrap();
        let (_, headers, _) = transport.captured.lock().unwrap().clone().unwrap();
        let authorization = headers
            .iter()
            .find(|(key, _)| key == "Authorization")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(authorization.contains("x-security-token"));
    }

    #[test]
    fn sql_length_is_enforced() {
        let api = client(FakeTransport::ok("{}"));
        assert!(matches!(
            api.execute_sql(""),
            Err(DataApiError::SqlLength(0))
        ));
        let long = "x".repeat(MAX_SQL_CHARS + 1);
        assert!(matches!(
            api.execute_sql(&long),
            Err(DataApiError::SqlLength(_))
        ));
    }

    #[test]
    fn http_error_is_mapped() {
        let transport = Arc::new(FakeTransport {
            response: Ok(HttpResponse {
                status: 403,
                body: "forbidden".into(),
            }),
            captured: Mutex::new(None),
        });
        let api = client(transport);
        assert_eq!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Http {
                status: 403,
                body: "forbidden".into()
            })
        );
    }

    #[test]
    fn transport_error_is_mapped() {
        let transport = Arc::new(FakeTransport {
            response: Err("connection refused".into()),
            captured: Mutex::new(None),
        });
        let api = client(transport);
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Transport(_))
        ));
    }

    #[test]
    fn malformed_response_is_protocol_error() {
        let api = client(FakeTransport::ok(r#"{"columns":[]}"#));
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Protocol(_))
        ));
    }

    #[test]
    fn renders_all_value_kinds() {
        let statement = Statement::new(
            "t",
            "INSERT INTO t VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            vec![
                Value::Null,
                Value::Bool(true),
                Value::SmallInt(7),
                Value::Int(-3),
                Value::BigInt(9_000_000_000),
                Value::text("o'brien"),
                Value::json(br#"{"k":1}"#.to_vec()),
                Value::TimestampMicros(1_700_000_000_000_000),
                Value::BigIntArray(vec![1, 2]),
                Value::TextArray(vec!["a".into(), "b".into()]),
            ],
        );
        let sql = render_sql(&statement).unwrap();
        assert_eq!(
            sql,
            "INSERT INTO t VALUES (NULL,TRUE,7,-3,9000000000,'o''brien','{\"k\":1}'::jsonb,to_timestamp(1700000000000000::double precision / 1000000),ARRAY[1,2]::bigint[],ARRAY['a','b']::text[])"
        );
    }

    #[test]
    fn does_not_substitute_inside_string_literal() {
        let statement = Statement::new("t", "SELECT '$1', $1", vec![Value::text("x")]);
        assert_eq!(render_sql(&statement).unwrap(), "SELECT '$1', 'x'");
    }

    #[test]
    fn empty_arrays_render_typed() {
        let statement = Statement::new(
            "t",
            "SELECT $1, $2",
            vec![Value::BigIntArray(vec![]), Value::TextArray(vec![])],
        );
        assert_eq!(
            render_sql(&statement).unwrap(),
            "SELECT ARRAY[]::bigint[], ARRAY[]::text[]"
        );
    }

    #[test]
    fn out_of_range_parameter_is_render_error() {
        let statement = Statement::new("t", "SELECT $2", vec![Value::Int(1)]);
        assert!(matches!(
            render_sql(&statement),
            Err(DataApiError::Render(_))
        ));
    }

    #[test]
    fn query_maps_cells_heuristically() {
        let transport = FakeTransport::ok(
            r#"{"columns":["a","b","c","d","e"],"rows":[[null,true,42,"txt",{"k":1}]],"row_count":1,"is_select":true}"#,
        );
        let api = Arc::new(client(transport));
        let db = DataApiLakeBase::new(api);
        let mut tx = crate::lakebase::fake::block_on(db.begin()).unwrap();
        let rows =
            crate::lakebase::fake::block_on(tx.query(Statement::new("t", "SELECT 1", vec![])))
                .unwrap();
        let row = &rows[0];
        assert!(row.is_null(0));
        assert_eq!(row.get(1), Some(&Value::Bool(true)));
        assert_eq!(row.int(2), Some(42));
        assert_eq!(row.text(3), Some("txt"));
        assert!(matches!(row.get(4), Some(Value::Json(_))));
        crate::lakebase::fake::block_on(tx.commit()).unwrap();
    }

    #[test]
    fn execute_returns_row_count_and_commit_is_noop() {
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":3,"is_select":false}"#);
        let api = Arc::new(client(transport));
        let db = DataApiLakeBase::new(api);
        let mut tx = crate::lakebase::fake::block_on(db.begin()).unwrap();
        let affected = crate::lakebase::fake::block_on(tx.execute(Statement::new(
            "t",
            "UPDATE t SET x=1",
            vec![],
        )))
        .unwrap();
        assert_eq!(affected, 3);
        crate::lakebase::fake::block_on(tx.rollback()).unwrap();
    }
}
