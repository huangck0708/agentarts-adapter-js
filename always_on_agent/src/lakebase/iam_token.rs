//! IAM 用户 Token 获取流程（契约 `X-Auth-Token` 必填 M，设计 §2.5.1/§8.4）。
//!
//! LakeBase Data API（`POST .../execute`）要求每请求携带 `X-Auth-Token`（IAM 用户
//! Token）。本模块实现该 Token 的**获取与缓存刷新**，对齐华为云「获取 IAM 用户 Token
//! （使用密码）」接口（`iam_30_0001`，`POST /v3/auth/tokens`）：
//!
//! - 认证方式：`auth.identity.methods=["password"]`，`password.user` 携账号名
//!   （`domain.name`）、IAM 用户名（`name`）、密码（`password`）；`auth.scope` 取
//!   `project`（区域级服务，如 LakeBase Data API）或 `domain`（全局服务）。
//! - 响应：`201`，Token 在响应头 `X-Subject-Token`；有效期在响应体 `token.expires_at`
//!   （UTC RFC3339）。Token 有效期 24h，**缓存复用、到期前刷新**（提前
//!   [`REFRESH_MARGIN_MICROS`] 刷新，避免频繁调用）。
//! - 凭据来源：平台侧经环境变量提供（`ALWAYS_ON_AGENT_LAKEBASE_IAM_*`，见各常量），
//!   与 AK/SK 委托链（[`super::credential`]）并行——AK/SK 仍用于 V11 请求签名，
//!   IAM 用户 Token 用于 `X-Auth-Token` 头。两者职责不同，不互相替代。
//!
//! 传输经 [`IamTransport`] 缝抽象（响应携头部以取 `X-Subject-Token`），`http` feature
//! 下接真实 [`UreqIamTransport`]，逻辑层以 fake 覆盖测试；时间经 [`Clock`] 缝注入，
//! 缓存到期判定不依赖真实 sleep。[`IamTokenProvider::refresh`] 强制重新获取，供调用方
//! 在网关返回「The token must be updated」（Token 中途失效）时刷新重试。
//!
//! 缺省（未配置 IAM 用户名/密码/账号名）时获取流程不激活，Data API 退回 V11 签名
//! 通道（设计 §11：若网关以 V11 签名替代 IAM Token 须联调记录差异，否则 401）。

use super::config::{REGION_ENV, SDK_REGION_ENV};
use super::time::{Clock, SystemClock, micros_since_epoch, parse_rfc3339};
use crate::inbox::json::{Json, write_json_string};
use std::env;
use std::fmt;
use std::sync::{Arc, Mutex};

/// IAM 用户名（`password.user.name`）。
pub const IAM_USERNAME_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_USERNAME";
/// IAM 用户密码（`password.user.password`，密件，不入日志）。
pub const IAM_PASSWORD_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_PASSWORD";
/// 账号名（`password.user.domain.name`，华为云主账号名）。
pub const IAM_DOMAIN_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_DOMAIN_NAME";
/// IAM endpoint 覆盖（缺省按区域推导 `https://iam.{region}.myhuaweicloud.com`，
/// 无区域时用全局 `https://iam.myhuaweicloud.com`）。
pub const IAM_ENDPOINT_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_ENDPOINT";
/// Token 作用域项目名（`auth.scope.project.name`，缺省取区域）；设置后为 project 作用域。
pub const IAM_PROJECT_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_PROJECT_NAME";
/// Token 作用域类型覆盖：`domain` 强制全局作用域；缺省 project（无项目名/区域时退 domain）。
pub const IAM_SCOPE_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_IAM_SCOPE";

/// 到期前刷新裕量（5 分钟）：缓存 Token 距到期不足此值即重新获取。
pub const REFRESH_MARGIN_MICROS: i64 = 5 * 60 * 1_000_000;
/// 响应缺 `expires_at` 时的保守缓存有效期（1 小时）：未知到期则短期复用、尽快刷新。
pub const FALLBACK_TTL_MICROS: i64 = 60 * 60 * 1_000_000;

/// IAM Token 获取失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IamTokenError {
    /// 配置缺失/非法（用户名/密码/账号名/endpoint/作用域）。
    Config(String),
    /// 传输层失败（连接 / TLS / 超时）。
    Transport(String),
    /// 非 2xx 响应。
    Http { status: u16, body: String },
    /// 响应协议错误（缺 `X-Subject-Token` 头等）。
    Protocol(String),
}

impl fmt::Display for IamTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(detail) => write!(f, "IAM token config invalid: {detail}"),
            Self::Transport(detail) => write!(f, "IAM token transport failed: {detail}"),
            Self::Http { status, body } => {
                write!(f, "IAM token endpoint returned {status}: {body}")
            }
            Self::Protocol(detail) => write!(f, "IAM token response malformed: {detail}"),
        }
    }
}

impl std::error::Error for IamTokenError {}

/// Token 作用域（`auth.scope`）：project（区域级）或 domain（全局）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenScope {
    Project { name: String },
    Domain { name: String },
}

impl TokenScope {
    fn name(&self) -> &str {
        match self {
            Self::Project { name } | Self::Domain { name } => name,
        }
    }
}

/// IAM 用户 Token 获取配置（password 法）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IamTokenConfig {
    /// IAM endpoint（不含尾斜杠，如 `https://iam.cn-north-4.myhuaweicloud.com`）。
    pub endpoint: String,
    /// IAM 用户名。
    pub username: String,
    /// IAM 用户密码（密件）。
    pub password: String,
    /// 账号名（主账号）。
    pub domain_name: String,
    /// Token 作用域。
    pub scope: TokenScope,
}

impl IamTokenConfig {
    /// 构造并校验（endpoint/用户名/账号名/作用域名非空，密码非空）。
    pub fn new(
        endpoint: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        domain_name: impl Into<String>,
        scope: TokenScope,
    ) -> Result<Self, IamTokenError> {
        let endpoint = endpoint.into();
        let username = username.into();
        let password = password.into();
        let domain_name = domain_name.into();
        if endpoint.trim().is_empty() {
            return Err(IamTokenError::Config(
                "IAM endpoint must not be empty".to_owned(),
            ));
        }
        if username.trim().is_empty() {
            return Err(IamTokenError::Config(format!(
                "{IAM_USERNAME_ENV} must not be empty"
            )));
        }
        if password.is_empty() {
            return Err(IamTokenError::Config(format!(
                "{IAM_PASSWORD_ENV} must not be empty"
            )));
        }
        if domain_name.trim().is_empty() {
            return Err(IamTokenError::Config(format!(
                "{IAM_DOMAIN_ENV} must not be empty"
            )));
        }
        if scope.name().trim().is_empty() {
            return Err(IamTokenError::Config(
                "IAM token scope name must not be empty".to_owned(),
            ));
        }
        Ok(Self {
            endpoint: endpoint.trim().to_owned(),
            username,
            password,
            domain_name,
            scope,
        })
    }

    /// 从环境变量读取配置。需同时提供用户名/密码/账号名；endpoint 缺省按区域推导，
    /// 作用域缺省 project（项目名取 [`IAM_PROJECT_ENV`] 或区域），无项目名/区域时退 domain。
    pub fn from_env() -> Result<Self, IamTokenError> {
        let username = non_empty_env(IAM_USERNAME_ENV)
            .ok_or_else(|| IamTokenError::Config(format!("missing {IAM_USERNAME_ENV}")))?;
        let password = non_empty_env(IAM_PASSWORD_ENV)
            .ok_or_else(|| IamTokenError::Config(format!("missing {IAM_PASSWORD_ENV}")))?;
        let domain_name = non_empty_env(IAM_DOMAIN_ENV)
            .ok_or_else(|| IamTokenError::Config(format!("missing {IAM_DOMAIN_ENV}")))?;
        let region = non_empty_env(REGION_ENV).or_else(|| non_empty_env(SDK_REGION_ENV));
        let endpoint = non_empty_env(IAM_ENDPOINT_ENV).unwrap_or_else(|| match &region {
            Some(region) => format!("https://iam.{region}.myhuaweicloud.com"),
            None => "https://iam.myhuaweicloud.com".to_owned(),
        });
        let scope = if env::var(IAM_SCOPE_ENV).ok().as_deref() == Some("domain") {
            TokenScope::Domain {
                name: domain_name.clone(),
            }
        } else {
            match non_empty_env(IAM_PROJECT_ENV).or(region) {
                Some(name) => TokenScope::Project { name },
                None => TokenScope::Domain {
                    name: domain_name.clone(),
                },
            }
        };
        Self::new(endpoint, username, password, domain_name, scope)
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.trim().is_empty())
}

/// 构造 password 法请求体（`POST /v3/auth/tokens`）。字符串值经最小 JSON 转义。
pub fn build_request_body(config: &IamTokenConfig) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        b"{\"auth\":{\"identity\":{\"methods\":[\"password\"],\"password\":{\"user\":{\"domain\":{\"name\":",
    );
    write_json_string(&mut out, &config.domain_name);
    out.extend_from_slice(b"},\"name\":");
    write_json_string(&mut out, &config.username);
    out.extend_from_slice(b",\"password\":");
    write_json_string(&mut out, &config.password);
    out.extend_from_slice(b"}}}},\"scope\":");
    match &config.scope {
        TokenScope::Project { name } => {
            out.extend_from_slice(b"{\"project\":{\"name\":");
            write_json_string(&mut out, name);
            out.extend_from_slice(b"}}");
        }
        TokenScope::Domain { name } => {
            out.extend_from_slice(b"{\"domain\":{\"name\":");
            write_json_string(&mut out, name);
            out.extend_from_slice(b"}}");
        }
    }
    out.extend_from_slice(b"}}");
    out
}

/// IAM HTTP 响应（携头部，便于取 `X-Subject-Token`）。
#[derive(Debug, Clone)]
pub struct IamHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// 传输缝：发送一个 IAM Token 获取 POST。失败以字符串描述（映射 [`IamTokenError::Transport`]）。
pub trait IamTransport: Send + Sync {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<IamHttpResponse, String>;
}

impl<T: IamTransport + ?Sized> IamTransport for Arc<T> {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<IamHttpResponse, String> {
        (**self).post(url, headers, body)
    }
}

/// 基于 `ureq`（rustls）的真实 IAM 传输。仅在 `http` feature 下编译。
#[cfg(feature = "http")]
pub struct UreqIamTransport {
    agent: ureq::Agent,
}

#[cfg(feature = "http")]
impl UreqIamTransport {
    pub fn new(timeout: std::time::Duration) -> Self {
        Self {
            agent: ureq::AgentBuilder::new().timeout(timeout).build(),
        }
    }
}

#[cfg(feature = "http")]
impl Default for UreqIamTransport {
    fn default() -> Self {
        Self::new(std::time::Duration::from_secs(30))
    }
}

#[cfg(feature = "http")]
impl IamTransport for UreqIamTransport {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<IamHttpResponse, String> {
        let mut request = self.agent.post(url);
        for (key, value) in headers {
            request = request.set(key, value);
        }
        // ureq 把非 2xx 作为 Err(Status) 返回；还原响应以取头部/体交由上层判定。
        let response = match request.send_bytes(body) {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(error)) => return Err(error.to_string()),
        };
        let status = response.status();
        let headers = response
            .headers_names()
            .into_iter()
            .filter_map(|name| response.header(&name).map(|value| (name, value.to_owned())))
            .collect();
        let body = response.into_string().map_err(|error| error.to_string())?;
        Ok(IamHttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// IAM 用户 Token 来源缝：返回一个有效 Token（内部缓存、到期前刷新）。
pub trait IamTokenProvider: Send + Sync {
    /// 取有效 Token（缓存命中且未近到期则复用，否则重新获取）。
    fn token(&self) -> Result<String, IamTokenError>;
    /// 强制重新获取（绕过缓存）；供网关返回「The token must be updated」时刷新重试。
    /// 默认实现等同 [`Self::token`]（无缓存的来源无需特殊处理）。
    fn refresh(&self) -> Result<String, IamTokenError> {
        self.token()
    }
}

#[derive(Debug, Clone)]
struct CachedToken {
    token: String,
    expires_at_micros: i64,
}

/// 带缓存的 IAM 用户 Token 客户端（password 法）。缓存到期前刷新；并发请求经锁串行化
/// 以避免对 IAM 端点的惊群。时间经 [`Clock`] 注入，便于测试驱动到期路径。
pub struct IamTokenClient<T: IamTransport> {
    config: IamTokenConfig,
    transport: T,
    clock: Arc<dyn Clock>,
    cache: Mutex<Option<CachedToken>>,
}

impl<T: IamTransport> IamTokenClient<T> {
    /// 以真实系统时钟构造。
    pub fn new(config: IamTokenConfig, transport: T) -> Self {
        Self::with_clock(config, transport, Arc::new(SystemClock))
    }

    /// 以指定时钟构造（测试注入）。
    pub fn with_clock(config: IamTokenConfig, transport: T, clock: Arc<dyn Clock>) -> Self {
        Self {
            config,
            transport,
            clock,
            cache: Mutex::new(None),
        }
    }

    fn fetch(&self) -> Result<CachedToken, IamTokenError> {
        let url = format!(
            "{}/v3/auth/tokens?nocatalog=true",
            self.config.endpoint.trim_end_matches('/')
        );
        let body = build_request_body(&self.config);
        let headers = [(
            "content-type".to_owned(),
            "application/json;charset=utf8".to_owned(),
        )];
        let response = self
            .transport
            .post(&url, &headers, &body)
            .map_err(IamTokenError::Transport)?;
        if !(200..300).contains(&response.status) {
            return Err(IamTokenError::Http {
                status: response.status,
                body: response.body,
            });
        }
        let token = header_value(&response.headers, "X-Subject-Token")
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                IamTokenError::Protocol("IAM response missing X-Subject-Token header".to_owned())
            })?
            .to_owned();
        let now_micros = micros_since_epoch(self.clock.now());
        let expires_at_micros = parse_expires_at(&response.body, now_micros);
        Ok(CachedToken {
            token,
            expires_at_micros,
        })
    }
}

impl<T: IamTransport> IamTokenProvider for IamTokenClient<T> {
    fn token(&self) -> Result<String, IamTokenError> {
        let now = micros_since_epoch(self.clock.now());
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let cached_valid = match cache.as_ref() {
            Some(cached) if now + REFRESH_MARGIN_MICROS < cached.expires_at_micros => {
                Some(cached.token.clone())
            }
            _ => None,
        };
        if let Some(token) = cached_valid {
            return Ok(token);
        }
        let fetched = self.fetch()?;
        let token = fetched.token.clone();
        *cache = Some(fetched);
        Ok(token)
    }

    fn refresh(&self) -> Result<String, IamTokenError> {
        let fetched = self.fetch()?;
        let token = fetched.token.clone();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(fetched);
        Ok(token)
    }
}

/// 大小写不敏感取头部值。
fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// 解析响应体 `token.expires_at`（UTC RFC3339）为微秒；缺失/非法时用保守 fallback。
fn parse_expires_at(body: &str, now_micros: i64) -> i64 {
    let parsed = Json::parse(body.as_bytes()).ok();
    let expires_text = parsed
        .as_ref()
        .and_then(|json| json.get("token"))
        .and_then(|token| token.str_field("expires_at"));
    match expires_text.and_then(parse_rfc3339) {
        Some(time) => micros_since_epoch(time),
        None => now_micros + FALLBACK_TTL_MICROS,
    }
}

/// 从环境变量构造默认 IAM Token 来源（`http` feature）。未完整配置用户名/密码/账号名
/// 时返回 `None`（获取流程不激活，Data API 退回 V11 签名通道）。
#[cfg(feature = "http")]
pub fn default_iam_token_provider() -> Option<Arc<dyn IamTokenProvider>> {
    let config = IamTokenConfig::from_env().ok()?;
    Some(Arc::new(IamTokenClient::new(
        config,
        UreqIamTransport::default(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lakebase::fake::FakeClock;
    use std::collections::VecDeque;
    use std::time::{Duration, UNIX_EPOCH};

    /// 进程序全局环境变量互斥：from_env 测试串行化，避免并行 set/remove 竞态。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn config(scope: TokenScope) -> IamTokenConfig {
        IamTokenConfig::new(
            "https://iam.cn-north-4.myhuaweicloud.com",
            "iam-user",
            "p@ss\"word",
            "domain-account",
            scope,
        )
        .unwrap()
    }

    fn ok_response(token: &str, expires_at: &str) -> Result<IamHttpResponse, String> {
        Ok(IamHttpResponse {
            status: 201,
            headers: vec![("X-Subject-Token".to_owned(), token.to_owned())],
            body: format!("{{\"token\":{{\"expires_at\":\"{expires_at}\"}}}}"),
        })
    }

    type Captured = (String, Vec<(String, String)>, Vec<u8>);

    struct FakeIamTransport {
        queue: Mutex<VecDeque<Result<IamHttpResponse, String>>>,
        calls: Mutex<Vec<Captured>>,
    }

    impl FakeIamTransport {
        fn new(responses: Vec<Result<IamHttpResponse, String>>) -> Arc<Self> {
            Arc::new(Self {
                queue: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl IamTransport for FakeIamTransport {
        fn post(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &[u8],
        ) -> Result<IamHttpResponse, String> {
            self.calls
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.to_vec(), body.to_vec()));
            let mut queue = self.queue.lock().unwrap();
            if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue.front().cloned().unwrap()
            }
        }
    }

    #[test]
    fn request_body_password_project_scope() {
        let body = build_request_body(&config(TokenScope::Project {
            name: "cn-north-4".into(),
        }));
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "{\"auth\":{\"identity\":{\"methods\":[\"password\"],\"password\":{\"user\":{\"domain\":{\"name\":\"domain-account\"},\"name\":\"iam-user\",\"password\":\"p@ss\\\"word\"}}}},\"scope\":{\"project\":{\"name\":\"cn-north-4\"}}}}"
        );
    }

    #[test]
    fn request_body_domain_scope() {
        let body = build_request_body(&config(TokenScope::Domain {
            name: "domain-account".into(),
        }));
        let text = String::from_utf8(body).unwrap();
        assert!(text.ends_with("\"scope\":{\"domain\":{\"name\":\"domain-account\"}}}}"));
        assert!(text.contains("\"methods\":[\"password\"]"));
    }

    #[test]
    fn config_validation_rejects_empty_fields() {
        assert!(matches!(
            IamTokenConfig::new("", "u", "p", "d", TokenScope::Domain { name: "d".into() }),
            Err(IamTokenError::Config(_))
        ));
        assert!(matches!(
            IamTokenConfig::new(
                "https://iam.example",
                " ",
                "p",
                "d",
                TokenScope::Domain { name: "d".into() }
            ),
            Err(IamTokenError::Config(_))
        ));
        assert!(matches!(
            IamTokenConfig::new(
                "https://iam.example",
                "u",
                "",
                "d",
                TokenScope::Domain { name: "d".into() }
            ),
            Err(IamTokenError::Config(_))
        ));
        assert!(matches!(
            IamTokenConfig::new(
                "https://iam.example",
                "u",
                "p",
                "d",
                TokenScope::Project { name: " ".into() }
            ),
            Err(IamTokenError::Config(_))
        ));
    }

    #[test]
    fn token_fetches_then_caches() {
        let clock = Arc::new(FakeClock::new(UNIX_EPOCH));
        let transport = FakeIamTransport::new(vec![ok_response("TOKEN-A", "1970-01-02T00:00:00Z")]);
        let client = IamTokenClient::with_clock(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport.clone(),
            clock,
        );
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        assert_eq!(transport.call_count(), 1);
        // 缓存命中（距到期 24h，远大于刷新裕量）：不再调用 IAM。
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        assert_eq!(transport.call_count(), 1);
        let (url, headers, _) = transport.calls.lock().unwrap()[0].clone();
        assert_eq!(
            url,
            "https://iam.cn-north-4.myhuaweicloud.com/v3/auth/tokens?nocatalog=true"
        );
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "application/json;charset=utf8")
        );
    }

    #[test]
    fn token_refreshes_near_expiry() {
        let clock = Arc::new(FakeClock::new(UNIX_EPOCH));
        // 首个 Token 10 分钟后到期；推进 6 分钟 → now+5min 裕量越过到期 → 重新获取。
        let transport = FakeIamTransport::new(vec![
            ok_response("TOKEN-A", "1970-01-01T00:10:00Z"),
            ok_response("TOKEN-B", "1970-01-01T01:00:00Z"),
        ]);
        let client = IamTokenClient::with_clock(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport.clone(),
            clock.clone(),
        );
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        assert_eq!(transport.call_count(), 1);
        clock.advance(Duration::from_secs(6 * 60));
        assert_eq!(client.token().unwrap(), "TOKEN-B");
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn refresh_forces_refetch_even_when_cached() {
        let clock = Arc::new(FakeClock::new(UNIX_EPOCH));
        let transport = FakeIamTransport::new(vec![
            ok_response("TOKEN-A", "1970-01-02T00:00:00Z"),
            ok_response("TOKEN-B", "1970-01-02T00:00:00Z"),
        ]);
        let client = IamTokenClient::with_clock(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport.clone(),
            clock,
        );
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        assert_eq!(client.refresh().unwrap(), "TOKEN-B");
        assert_eq!(transport.call_count(), 2);
        // 刷新后缓存为新 Token。
        assert_eq!(client.token().unwrap(), "TOKEN-B");
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn missing_subject_token_is_protocol_error() {
        let transport = FakeIamTransport::new(vec![Ok(IamHttpResponse {
            status: 201,
            headers: vec![],
            body: "{}".into(),
        })]);
        let client = IamTokenClient::new(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport,
        );
        assert!(matches!(client.token(), Err(IamTokenError::Protocol(_))));
    }

    #[test]
    fn http_error_is_mapped() {
        let transport = FakeIamTransport::new(vec![Ok(IamHttpResponse {
            status: 401,
            headers: vec![],
            body: "unauthorized".into(),
        })]);
        let client = IamTokenClient::new(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport,
        );
        assert_eq!(
            client.token(),
            Err(IamTokenError::Http {
                status: 401,
                body: "unauthorized".into()
            })
        );
    }

    #[test]
    fn transport_error_is_mapped() {
        let transport = FakeIamTransport::new(vec![Err("connection refused".into())]);
        let client = IamTokenClient::new(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport,
        );
        assert!(matches!(client.token(), Err(IamTokenError::Transport(_))));
    }

    #[test]
    fn missing_expires_at_uses_conservative_fallback() {
        let clock = Arc::new(FakeClock::new(UNIX_EPOCH));
        let transport = FakeIamTransport::new(vec![
            Ok(IamHttpResponse {
                status: 201,
                headers: vec![("X-Subject-Token".into(), "TOKEN-A".into())],
                body: "{}".into(),
            }),
            ok_response("TOKEN-B", "1970-01-02T00:00:00Z"),
        ]);
        let client = IamTokenClient::with_clock(
            config(TokenScope::Project {
                name: "cn-north-4".into(),
            }),
            transport.clone(),
            clock.clone(),
        );
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        // fallback 1h：30 分钟后仍缓存命中。
        clock.advance(Duration::from_secs(30 * 60));
        assert_eq!(client.token().unwrap(), "TOKEN-A");
        assert_eq!(transport.call_count(), 1);
        // 推进至 2 小时 → 越过 fallback 有效期 → 重新获取。
        clock.advance(Duration::from_secs(90 * 60));
        assert_eq!(client.token().unwrap(), "TOKEN-B");
        assert_eq!(transport.call_count(), 2);
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let headers = vec![("x-subject-token".to_owned(), "T".to_owned())];
        assert_eq!(header_value(&headers, "X-Subject-Token"), Some("T"));
        assert_eq!(header_value(&headers, "X-Missing"), None);
    }

    #[test]
    fn from_env_builds_project_scope_from_region() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe {
            env::set_var(IAM_USERNAME_ENV, "env-user");
            env::set_var(IAM_PASSWORD_ENV, "env-pass");
            env::set_var(IAM_DOMAIN_ENV, "env-domain");
            env::set_var(REGION_ENV, "cn-north-4");
            env::remove_var(IAM_ENDPOINT_ENV);
            env::remove_var(IAM_PROJECT_ENV);
            env::remove_var(IAM_SCOPE_ENV);
        }
        let config = IamTokenConfig::from_env().unwrap();
        assert_eq!(config.endpoint, "https://iam.cn-north-4.myhuaweicloud.com");
        assert_eq!(
            config.scope,
            TokenScope::Project {
                name: "cn-north-4".into()
            }
        );
        unsafe {
            env::remove_var(IAM_USERNAME_ENV);
            env::remove_var(IAM_PASSWORD_ENV);
            env::remove_var(IAM_DOMAIN_ENV);
            env::remove_var(REGION_ENV);
        }
    }

    #[test]
    fn from_env_domain_scope_override_and_endpoint() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe {
            env::set_var(IAM_USERNAME_ENV, "env-user");
            env::set_var(IAM_PASSWORD_ENV, "env-pass");
            env::set_var(IAM_DOMAIN_ENV, "env-domain");
            env::set_var(IAM_ENDPOINT_ENV, "https://iam.custom.example");
            env::set_var(IAM_SCOPE_ENV, "domain");
        }
        let config = IamTokenConfig::from_env().unwrap();
        assert_eq!(config.endpoint, "https://iam.custom.example");
        assert_eq!(
            config.scope,
            TokenScope::Domain {
                name: "env-domain".into()
            }
        );
        unsafe {
            env::remove_var(IAM_USERNAME_ENV);
            env::remove_var(IAM_PASSWORD_ENV);
            env::remove_var(IAM_DOMAIN_ENV);
            env::remove_var(IAM_ENDPOINT_ENV);
            env::remove_var(IAM_SCOPE_ENV);
        }
    }

    #[test]
    fn from_env_err_when_unconfigured() {
        let _env = ENV_LOCK.lock().unwrap();
        unsafe {
            env::remove_var(IAM_USERNAME_ENV);
            env::remove_var(IAM_PASSWORD_ENV);
            env::remove_var(IAM_DOMAIN_ENV);
        }
        assert!(matches!(
            IamTokenConfig::from_env(),
            Err(IamTokenError::Config(_))
        ));
    }
}
