//! LakeBase Data API 通道（华为云 Serverless LakeBase `POST .../execute`）。
//!
//! 定位（设计 §2.5.1/§7，决策 L1）：Data API 是**无状态同步单 SQL** 接口——无会话
//! 保持、无显式事务接口、无多语句原子块。据此存储层重写为**单语句幂等 SQL**：每个
//! store 操作一条原子 SQL，每次一个 execute 调用；跨语句一致性靠**条件 UPDATE 围栏**
//! （影响行数判定）而非事务原子性。[`DataApiClient`] 实现 [`super::LakeBase`] /
//! [`super::SqlTransaction`]：`begin` 返回一个轻量句柄，`commit`/`rollback` 为**空操作**
//! （每条语句即时自动提交，rollback 不可撤销已提交的写）；`execute` 取影响行数、
//! `query` 按声明列类型还原行。**无多语句事务原子性**——调用方不得把跨语句「先读后写」
//! 当作原子块；幂等/单活/围栏均已在单条 SQL 内用条件守卫表达。
//!
//! 类型还原（解决 Q9/Q10）：Data API 响应只返回列名与 JSON 值数组、**不返回列类型**。
//! 本通道经 [`super::column_types`] 的**按语句名声明的结果列类型清单**把 JSON 单元格
//! 还原为 typed [`Value`]（`TimestampMicros` / `Json` / `BigInt` 等）；未登记语句名的
//! `query` 报 Protocol 错。FakeDb 仍直接产 typed `Value`，列序/语义须与登记一致。
//!
//! 鉴权（L3）：请求以 [`super::sign`]（V11-HMAC-SHA256，与 agentarts-sdk 数据面签名器
//! 逐字节对拍；不签名 body/query，payload 恒为 UNSIGNED-PAYLOAD）签名；凭据见
//! [`super::credential`]（AK/SK＋可选 STS，逐请求解析、不缓存）。契约另要求
//! `X-Auth-Token`（IAM 用户 Token，§1.12 必填 M）：取值优先级为 ① 显式
//! `ALWAYS_ON_AGENT_LAKEBASE_AUTH_TOKEN` 覆盖 → ② [`super::iam_token`] 获取流程
//! （password 法 `iam_30_0001`，缓存复用、到期前刷新；经 [`IamTokenProvider`] 缝注入，
//! `http` feature 下 [`super::iam_token::default_iam_token_provider`] 按
//! `ALWAYS_ON_AGENT_LAKEBASE_IAM_*` 环境变量自动装配）→ ③ 均未提供则不附带该头，
//! 退回 V11 签名通道（设计 §11：若网关以 V11 签名替代 IAM Token 须联调记录差异，
//! 否则 401）。经获取流程取得的 Token 若被网关以 401「The token must be updated」
//! 拒绝（中途失效），强制 [`IamTokenProvider::refresh`] 刷新一次重试。获取流程失败
//! 映射为 [`DataApiError::Credential`]，不静默丢弃。响应字段 columns/rows/row_count/
//! is_select 全可选（O），解析容忍缺失（rows=[]、is_select 按行推断、row_count 默认 0）。

use super::column_types;
use super::config::{ConfigError, DataApiConfig, split_url};
use super::credential::{Credential, CredentialError, CredentialProvider};
use super::iam_token::IamTokenProvider;
use super::sign::{SignRequest, format_sdk_date, sign};
use super::{LakeBase, Row, SqlTransaction, Statement, Transaction, Value};
use crate::inbox::json::{Json, write_json_string};
use std::env;
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

/// Data API 单条 SQL 长度上限（字符数，契约 1~10000）。
pub const MAX_SQL_CHARS: usize = 10000;

/// 显式 IAM 用户 Token 覆盖（契约 `X-Auth-Token` 必填 M）。设置本变量时优先于
/// [`super::iam_token`] 获取流程；均未提供时退回 V11 签名通道（设计 §11）。
pub const AUTH_TOKEN_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_AUTH_TOKEN";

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

/// Data API 客户端：签名并执行 SQL。凭据逐请求解析、不缓存；IAM 用户 Token 经
/// [`IamTokenProvider`] 缓存复用（到期前刷新）。
#[derive(Clone)]
pub struct DataApiClient {
    config: DataApiConfig,
    credentials: Arc<dyn CredentialProvider>,
    transport: Arc<dyn HttpTransport>,
    iam_token: Option<Arc<dyn IamTokenProvider>>,
}

impl DataApiClient {
    /// 以真实传输构造（需 `http` feature）。若环境变量完整配置了 IAM 用户名/密码/账号名，
    /// 自动装配 [`super::iam_token::default_iam_token_provider`] 获取流程。
    #[cfg(feature = "http")]
    pub fn new(config: DataApiConfig, credentials: Arc<dyn CredentialProvider>) -> Self {
        let client = Self::with_transport(config, credentials, Arc::new(UreqTransport::default()));
        match super::iam_token::default_iam_token_provider() {
            Some(provider) => client.with_iam_token(provider),
            None => client,
        }
    }

    /// 以指定传输构造（测试注入）。IAM Token 获取流程缺省不装配。
    pub fn with_transport(
        config: DataApiConfig,
        credentials: Arc<dyn CredentialProvider>,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            config,
            credentials,
            transport,
            iam_token: None,
        }
    }

    /// 装配 IAM 用户 Token 获取流程（链式）。`X-Auth-Token` 取值仍优先显式
    /// [`AUTH_TOKEN_ENV`] 覆盖，其次本来源。
    pub fn with_iam_token(mut self, provider: Arc<dyn IamTokenProvider>) -> Self {
        self.iam_token = Some(provider);
        self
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
        let mut sql_body = Vec::new();
        sql_body.extend_from_slice(b"{\"sql\":");
        write_json_string(&mut sql_body, sql);
        sql_body.push(b'}');

        let credential = self.credentials.resolve()?;
        if self.config.region.trim().is_empty() {
            return Err(DataApiError::Config(
                "V11 signing requires a region; set ALWAYS_ON_AGENT_LAKEBASE_REGION (or HUAWEICLOUD_SDK_REGION)".to_owned(),
            ));
        }
        let url = self.config.execute_url();
        let (host, path) = split_url(&url)
            .ok_or_else(|| DataApiError::Config(format!("invalid execute URL: {url}")))?;

        // X-Auth-Token（IAM 用户 Token，契约必填 M）取值优先级：
        // ① 显式 env 覆盖 → ② IAM 获取流程（失败映射 Credential，不静默丢弃）→ ③ 无。
        let env_token = env::var(AUTH_TOKEN_ENV)
            .ok()
            .filter(|t| !t.trim().is_empty());
        let auth_token = match (&env_token, &self.iam_token) {
            (Some(token), _) => Some(token.clone()),
            (None, Some(provider)) => Some(provider.token().map_err(|error| {
                DataApiError::Credential(format!("IAM token acquisition failed: {error}"))
            })?),
            (None, None) => None,
        };

        let result = self.dispatch(
            &sql_body,
            &credential,
            &host,
            &path,
            &url,
            auth_token.as_deref(),
        );
        // 经获取流程取得的 Token 被网关以 401「The token must be updated」拒绝（中途
        // 失效）→ 强制刷新一次重试（显式 env 覆盖不刷新，由调用方负责）。
        let retry_provider = match (&self.iam_token, &result) {
            (Some(provider), Err(DataApiError::Http { status: 401, body }))
                if env_token.is_none() && body.contains("token must be updated") =>
            {
                Some(provider)
            }
            _ => None,
        };
        if let Some(provider) = retry_provider {
            let fresh = provider.refresh().map_err(|error| {
                DataApiError::Credential(format!("IAM token refresh failed: {error}"))
            })?;
            return self.dispatch(&sql_body, &credential, &host, &path, &url, Some(&fresh));
        }
        result
    }

    /// 签名并发送一次 execute 请求（携带可选 `X-Auth-Token`），解析响应。
    fn dispatch(
        &self,
        sql_body: &[u8],
        credential: &Credential,
        host: &str,
        path: &str,
        url: &str,
        auth_token: Option<&str>,
    ) -> Result<ExecuteResponse, DataApiError> {
        let sdk_date = format_sdk_date(SystemTime::now());
        let mut extra_headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        if let Some(token) = &credential.security_token {
            extra_headers.push(("X-Security-Token".to_owned(), token.clone()));
        }
        if let Some(token) = auth_token {
            extra_headers.push(("X-Auth-Token".to_owned(), token.to_owned()));
        }
        let signed = sign(&SignRequest {
            method: "POST",
            host,
            path,
            region: &self.config.region,
            extra_headers: &extra_headers,
            access_key: &credential.access_key,
            secret_key: &credential.secret_key,
            sdk_date: &sdk_date,
        });
        let response = self
            .transport
            .post(url, &signed.headers, sql_body)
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

/// Data API 事务句柄：单语句自动提交，`commit`/`rollback` 为空操作。
///
/// 无多语句事务原子性——每条 `execute`/`query` 即时自动提交，`rollback` 不能撤销
/// 已提交的写。跨语句一致性由 store 层的条件 UPDATE 围栏（影响行数判定）保证。
pub struct DataApiTx {
    client: DataApiClient,
}

impl Transaction for DataApiTx {
    type Error = DataApiError;

    async fn commit(self) -> Result<(), DataApiError> {
        // 单语句已自动提交，无待提交事务。
        Ok(())
    }

    async fn rollback(self) -> Result<(), DataApiError> {
        // 无多语句事务可回滚；已自动提交的写不可撤销（空操作）。
        Ok(())
    }
}

impl LakeBase for DataApiClient {
    type Error = DataApiError;
    type Tx = DataApiTx;

    async fn begin(&self) -> Result<DataApiTx, DataApiError> {
        Ok(DataApiTx {
            client: self.clone(),
        })
    }
}

impl SqlTransaction for DataApiTx {
    async fn execute(&mut self, statement: Statement) -> Result<u64, DataApiError> {
        let response = self.client.execute_statement(&statement)?;
        Ok(response.row_count.max(0) as u64)
    }

    async fn query(&mut self, statement: Statement) -> Result<Vec<Row>, DataApiError> {
        let response = self.client.execute_statement(&statement)?;
        let types = column_types::result_column_types(statement.name).ok_or_else(|| {
            DataApiError::Protocol(format!(
                "no result column types declared for statement '{}'",
                statement.name
            ))
        })?;
        column_types::restore_rows(&response.rows, types).map_err(DataApiError::Protocol)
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
    // L3：columns/rows/row_count/is_select 全可选（O）。缺失按默认/推断处理，
    // 不得按必需解析否则 DDL/DML（无 columns/rows）会误报 Protocol。
    let columns = match value.get("columns") {
        Some(Json::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| DataApiError::Protocol("column name is not a string".to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(Json::Null) | None => Vec::new(),
        Some(_) => return Err(DataApiError::Protocol("columns is not an array".to_owned())),
    };
    let rows = match value.get("rows") {
        Some(Json::Array(items)) => items
            .iter()
            .map(|row| match row {
                Json::Array(cells) => Ok(cells.clone()),
                _ => Err(DataApiError::Protocol("row is not an array".to_owned())),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(Json::Null) | None => Vec::new(),
        Some(_) => return Err(DataApiError::Protocol("rows is not an array".to_owned())),
    };
    let row_count = number_field(&value, "row_count").unwrap_or(0);
    // is_select 缺失时按是否有结果行推断（有行视为查询）。
    let is_select = match value.get("is_select") {
        Some(Json::Bool(flag)) => *flag,
        Some(Json::Null) | None => !rows.is_empty(),
        Some(_) => {
            return Err(DataApiError::Protocol(
                "is_select is not a boolean".to_owned(),
            ));
        }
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
        // 非法 JSON / 字段类型错误仍报 Protocol；字段缺失（L3 可选）不再报错。
        let api = client(FakeTransport::ok(r#"{"columns":"not-an-array"}"#));
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Protocol(_))
        ));
        let api = client(FakeTransport::ok("not json"));
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Protocol(_))
        ));
    }

    #[test]
    fn optional_fields_tolerated_for_ddl() {
        // L3：DDL/DML 响应可缺 columns/rows/row_count/is_select，解析不报 Protocol。
        let api = client(FakeTransport::ok("{}"));
        let response = api.execute_sql("CREATE TABLE t (a int)").unwrap();
        assert!(response.columns.is_empty());
        assert!(response.rows.is_empty());
        assert_eq!(response.row_count, 0);
        assert!(!response.is_select);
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
    fn execute_statement_exposes_rows_and_row_count() {
        let transport = FakeTransport::ok(
            r#"{"columns":["a","b","c","d","e"],"rows":[[null,true,42,"txt",{"k":1}]],"row_count":1,"is_select":true}"#,
        );
        let api = client(transport);
        let response = api
            .execute_statement(&Statement::new("t", "SELECT 1", vec![]))
            .unwrap();
        assert_eq!(response.row_count, 1);
        assert!(response.is_select);
        assert_eq!(response.rows.len(), 1);
        // execute_statement 返回原始 JSON 值（运维/DDL 入口）；类型化还原发生在
        // LakeBase::query 路径，经 column_types 声明列清单还原为 typed Value。
        assert!(matches!(response.rows[0][2], Json::Number(_)));
    }

    #[test]
    fn execute_statement_reports_affected_rows() {
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":3,"is_select":false}"#);
        let api = client(transport);
        let response = api
            .execute_statement(&Statement::new("t", "UPDATE t SET x=1", vec![]))
            .unwrap();
        assert_eq!(response.row_count, 3);
        assert!(!response.is_select);
    }

    crate::async_test!(lakebase_query_restores_declared_column_types, {
        // inbox.select_ids_by_lease 声明结果列 [BigInt]；JSON Number 还原为 Value::BigInt。
        let transport =
            FakeTransport::ok(r#"{"columns":["n"],"rows":[[7]],"row_count":1,"is_select":true}"#);
        let api = client(transport);
        let mut tx = api.begin().await.unwrap();
        let rows = tx
            .query(Statement::new(
                "inbox.select_ids_by_lease",
                "SELECT 1",
                vec![],
            ))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get(0), Some(&Value::BigInt(7)));
        tx.commit().await.unwrap();
    });

    crate::async_test!(lakebase_query_unregistered_statement_is_protocol_error, {
        let api = client(FakeTransport::ok(r#"{"rows":[[1]]}"#));
        let mut tx = api.begin().await.unwrap();
        let result = tx
            .query(Statement::new("no.such_statement", "SELECT 1", vec![]))
            .await;
        assert!(matches!(result, Err(DataApiError::Protocol(_))));
        tx.rollback().await.unwrap();
    });

    crate::async_test!(lakebase_execute_returns_affected_rows, {
        let api = client(FakeTransport::ok(r#"{"row_count":4,"is_select":false}"#));
        let mut tx = api.begin().await.unwrap();
        let affected = tx
            .execute(Statement::new("t", "UPDATE t SET x=1", vec![]))
            .await
            .unwrap();
        assert_eq!(affected, 4);
        tx.commit().await.unwrap();
    });

    #[test]
    fn auth_token_header_attached_when_provided() {
        let _env = ENV_LOCK.lock().unwrap();
        // X-Auth-Token 仅在显式设置环境变量时附带（IAM 用户 Token 待决 §11）。
        unsafe { std::env::set_var(AUTH_TOKEN_ENV, "IAM-TOKEN-xyz") };
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":0,"is_select":false}"#);
        let api = client(transport.clone());
        api.execute_sql("SELECT 1").unwrap();
        let (_, headers, _) = transport.captured.lock().unwrap().clone().unwrap();
        assert!(
            headers
                .iter()
                .any(|(key, value)| key == "X-Auth-Token" && value == "IAM-TOKEN-xyz")
        );
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
    }

    use crate::lakebase::iam_token::IamTokenError;
    use std::collections::VecDeque;

    /// 进程序全局环境变量互斥：AUTH_TOKEN_ENV 测试串行化，避免并行 set/remove 竞态。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct FakeIamProvider {
        token: Result<String, IamTokenError>,
        refreshed: Result<String, IamTokenError>,
        refresh_calls: Mutex<usize>,
    }

    impl IamTokenProvider for FakeIamProvider {
        fn token(&self) -> Result<String, IamTokenError> {
            self.token.clone()
        }
        fn refresh(&self) -> Result<String, IamTokenError> {
            *self.refresh_calls.lock().unwrap() += 1;
            self.refreshed.clone()
        }
    }

    fn provider(token: Result<String, IamTokenError>) -> Arc<FakeIamProvider> {
        Arc::new(FakeIamProvider {
            refreshed: token.clone(),
            token,
            refresh_calls: Mutex::new(0),
        })
    }

    struct ScriptedTransport {
        responses: Mutex<VecDeque<Result<HttpResponse, String>>>,
        captured: Mutex<Vec<Captured>>,
    }

    impl HttpTransport for ScriptedTransport {
        fn post(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &[u8],
        ) -> Result<HttpResponse, String> {
            self.captured
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.to_vec(), body.to_vec()));
            let mut queue = self.responses.lock().unwrap();
            if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue.front().cloned().unwrap()
            }
        }
    }

    fn ok_body() -> HttpResponse {
        HttpResponse {
            status: 200,
            body: r#"{"columns":[],"rows":[],"row_count":0,"is_select":false}"#.into(),
        }
    }

    #[test]
    fn iam_provider_token_attached() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":0,"is_select":false}"#);
        let api = DataApiClient::with_transport(config(), credential(), transport.clone())
            .with_iam_token(provider(Ok("IAM-ACQUIRED".into())));
        api.execute_sql("SELECT 1").unwrap();
        let (_, headers, _) = transport.captured.lock().unwrap().clone().unwrap();
        assert!(
            headers
                .iter()
                .any(|(key, value)| key == "X-Auth-Token" && value == "IAM-ACQUIRED")
        );
    }

    #[test]
    fn env_override_precedes_iam_provider() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(AUTH_TOKEN_ENV, "ENV-TOKEN") };
        let transport =
            FakeTransport::ok(r#"{"columns":[],"rows":[],"row_count":0,"is_select":false}"#);
        let api = DataApiClient::with_transport(config(), credential(), transport.clone())
            .with_iam_token(provider(Ok("IAM-ACQUIRED".into())));
        api.execute_sql("SELECT 1").unwrap();
        let (_, headers, _) = transport.captured.lock().unwrap().clone().unwrap();
        assert!(
            headers
                .iter()
                .any(|(key, value)| key == "X-Auth-Token" && value == "ENV-TOKEN")
        );
        assert!(!headers.iter().any(|(_, value)| value == "IAM-ACQUIRED"));
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
    }

    #[test]
    fn iam_provider_failure_is_credential_error() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
        let api = DataApiClient::with_transport(config(), credential(), FakeTransport::ok("{}"))
            .with_iam_token(provider(Err(IamTokenError::Transport("iam down".into()))));
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Credential(_))
        ));
    }

    #[test]
    fn retry_once_on_token_must_be_updated() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
        let iam = Arc::new(FakeIamProvider {
            token: Ok("STALE".into()),
            refreshed: Ok("FRESH".into()),
            refresh_calls: Mutex::new(0),
        });
        let transport = Arc::new(ScriptedTransport {
            responses: Mutex::new(VecDeque::from([
                Ok(HttpResponse {
                    status: 401,
                    body: "The token must be updated".into(),
                }),
                Ok(ok_body()),
            ])),
            captured: Mutex::new(Vec::new()),
        });
        let api = DataApiClient::with_transport(config(), credential(), transport.clone())
            .with_iam_token(iam.clone());
        api.execute_sql("SELECT 1").unwrap();
        assert_eq!(*iam.refresh_calls.lock().unwrap(), 1);
        let captured = transport.captured.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(
            captured[0]
                .1
                .iter()
                .any(|(k, v)| k == "X-Auth-Token" && v == "STALE")
        );
        assert!(
            captured[1]
                .1
                .iter()
                .any(|(k, v)| k == "X-Auth-Token" && v == "FRESH")
        );
    }

    #[test]
    fn env_override_401_does_not_refresh() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var(AUTH_TOKEN_ENV, "ENV-TOKEN") };
        let iam = provider(Ok("IAM-ACQUIRED".into()));
        let transport = Arc::new(FakeTransport {
            response: Ok(HttpResponse {
                status: 401,
                body: "The token must be updated".into(),
            }),
            captured: Mutex::new(None),
        });
        let api = DataApiClient::with_transport(config(), credential(), transport)
            .with_iam_token(iam.clone());
        assert!(matches!(
            api.execute_sql("SELECT 1"),
            Err(DataApiError::Http { status: 401, .. })
        ));
        assert_eq!(*iam.refresh_calls.lock().unwrap(), 0);
        unsafe { std::env::remove_var(AUTH_TOKEN_ENV) };
    }
}
