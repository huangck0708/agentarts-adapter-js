//! Data API 通道配置：从环境变量读取 endpoint、租户/库标识与签名区域。
//!
//! 环境变量（与上游约定一致）：
//! - `ALWAYS_ON_AGENT_LAKEBASE_ENDPOINT`：服务基址，如
//!   `https://lakebase.cn-north-4.myhuaweicloud.com`（ scheme + host[:port]，可带路径前缀）。
//! - `ALWAYS_ON_AGENT_WORKSPACE_ID`：工作空间 id（32~36 字符）。
//! - `ALWAYS_ON_AGENT_LAKEBASE_ID`：lakebase id（UUID）。
//! - `ALWAYS_ON_AGENT_LAKEBASE_REGION`：V11 签名区域（如 `cn-north-4`）。V11 的
//!   credentialScope 含区域，必填。缺省时尝试从 endpoint 主机名推导
//!   （`service.region.myhuaweicloud.com` 取第二段）；裸 IP/自定义域名推导不出，
//!   必须显式设置本变量（或 `HUAWEICLOUD_SDK_REGION`），否则执行时报配置错误。
//!
//! 执行 URL 形如 `{endpoint}/v2/workspaces/{ws}/lakebases/{lb}/execute`。

use std::env;
use std::fmt;

pub const ENDPOINT_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_ENDPOINT";
pub const WORKSPACE_ENV: &str = "ALWAYS_ON_AGENT_WORKSPACE_ID";
pub const LAKEBASE_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_ID";
pub const REGION_ENV: &str = "ALWAYS_ON_AGENT_LAKEBASE_REGION";
pub const SDK_REGION_ENV: &str = "HUAWEICLOUD_SDK_REGION";

/// Data API 通道配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataApiConfig {
    pub endpoint: String,
    pub workspace_id: String,
    pub lakebase_id: String,
    /// V11 签名区域（credentialScope 组成部分）。可能为空（endpoint 推导不出且
    /// 未显式配置）；执行 SQL 前会校验非空。
    pub region: String,
}

/// 配置缺失或非法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Missing(&'static str),
    Invalid(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(name) => write!(f, "missing required environment variable {name}"),
            Self::Invalid(detail) => write!(f, "invalid Data API configuration: {detail}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl DataApiConfig {
    /// 校验并构造配置。
    pub fn new(
        endpoint: impl Into<String>,
        workspace_id: impl Into<String>,
        lakebase_id: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let endpoint = endpoint.into();
        let workspace_id = workspace_id.into();
        let lakebase_id = lakebase_id.into();
        if endpoint.trim().is_empty() {
            return Err(ConfigError::Missing(ENDPOINT_ENV));
        }
        if split_url(&endpoint).is_none() {
            return Err(ConfigError::Invalid(format!(
                "endpoint must be an http(s) URL with a host: {endpoint}"
            )));
        }
        let ws_len = workspace_id.chars().count();
        if !(32..=36).contains(&ws_len) {
            return Err(ConfigError::Invalid(format!(
                "workspace_id must be 32~36 characters, got {ws_len}"
            )));
        }
        if !is_uuid(&lakebase_id) {
            return Err(ConfigError::Invalid(format!(
                "lakebase_id must be a UUID: {lakebase_id}"
            )));
        }
        let region = derive_region(&endpoint);
        Ok(Self {
            endpoint,
            workspace_id,
            lakebase_id,
            region,
        })
    }

    /// 显式指定 V11 签名区域构造（区域非空）。
    pub fn with_region(
        endpoint: impl Into<String>,
        workspace_id: impl Into<String>,
        lakebase_id: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let region = region.into();
        if region.trim().is_empty() {
            return Err(ConfigError::Missing(REGION_ENV));
        }
        let mut config = Self::new(endpoint, workspace_id, lakebase_id)?;
        config.region = region;
        Ok(config)
    }

    /// 从环境变量读取配置。区域优先取 `ALWAYS_ON_AGENT_LAKEBASE_REGION`，其次
    /// `HUAWEICLOUD_SDK_REGION`，再次从 endpoint 推导。
    pub fn from_env() -> Result<Self, ConfigError> {
        let endpoint = env::var(ENDPOINT_ENV).map_err(|_| ConfigError::Missing(ENDPOINT_ENV))?;
        let workspace_id =
            env::var(WORKSPACE_ENV).map_err(|_| ConfigError::Missing(WORKSPACE_ENV))?;
        let lakebase_id = env::var(LAKEBASE_ENV).map_err(|_| ConfigError::Missing(LAKEBASE_ENV))?;
        let region = env::var(REGION_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                env::var(SDK_REGION_ENV)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            });
        match region {
            Some(region) => Self::with_region(endpoint, workspace_id, lakebase_id, region),
            None => Self::new(endpoint, workspace_id, lakebase_id),
        }
    }

    /// 完整执行 URL。
    pub fn execute_url(&self) -> String {
        format!(
            "{}/v2/workspaces/{}/lakebases/{}/execute",
            self.endpoint.trim_end_matches('/'),
            self.workspace_id,
            self.lakebase_id
        )
    }
}

/// 把 URL 拆为 `(host, path)`：host 含端口（若有），path 以 `/` 开头（无路径时为 `/`）。
/// 仅接受 `http://` / `https://`；非法返回 `None`。供签名取 host 与 canonicalURI。
pub fn split_url(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    if rest.is_empty() {
        return None;
    }
    let (host, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_owned(), path.to_owned()))
}

/// 从 endpoint 主机名推导 V11 区域：逐 label 扫描，取第一个形如区域标签的段
/// （`cn-north-4` / `ap-southeast-1`）。endpoint 可能带 uuid 前缀、service 前缀或
/// 多级子域，区域不在固定位置，不能按「第二段」取值；裸 IP / 自定义域名没有区域
/// 标签时返回空串，由调用方显式配置区域。
fn derive_region(endpoint: &str) -> String {
    let Some((host, _)) = split_url(endpoint) else {
        return String::new();
    };
    let host = host.split(':').next().unwrap_or(&host);
    host.split('.')
        .find(|label| is_region_label(label))
        .map(str::to_owned)
        .unwrap_or_default()
}

/// 区域标签：2-4 个小写字母开头 + 至少一个「小写字母/数字」中间段 + 末段全数字。
/// 例：cn-north-4、ap-southeast-1。uuid 段（字母数字混合、末段非纯数字）与
/// myhuaweicloud.com 等普通域名段不会命中。
fn is_region_label(label: &str) -> bool {
    let mut parts = label.split('-');
    let Some(head) = parts.next() else {
        return false;
    };
    if !(2..=4).contains(&head.len()) || !head.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let mut tails: Vec<&str> = parts.collect();
    if tails.len() < 2 {
        return false;
    }
    let Some(number) = tails.pop() else {
        return false;
    };
    !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
        && tails.iter().all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// 轻量 UUID 校验：36 字符、连字符位于 8/13/18/23，其余为十六进制。
fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "0123456789abcdef0123456789abcdef"; // 32
    const LB: &str = "123e4567-e89b-12d3-a456-426614174000";

    #[test]
    fn builds_execute_url() {
        let config =
            DataApiConfig::new("https://lakebase.cn-north-4.myhuaweicloud.com", WS, LB).unwrap();
        assert_eq!(
            config.execute_url(),
            "https://lakebase.cn-north-4.myhuaweicloud.com/v2/workspaces/0123456789abcdef0123456789abcdef/lakebases/123e4567-e89b-12d3-a456-426614174000/execute"
        );
    }

    #[test]
    fn trims_trailing_slash_and_keeps_path_prefix() {
        let config = DataApiConfig::new("https://h.example/base/", WS, LB).unwrap();
        assert_eq!(
            config.execute_url(),
            format!("https://h.example/base/v2/workspaces/{WS}/lakebases/{LB}/execute")
        );
    }

    #[test]
    fn split_url_host_and_path() {
        assert_eq!(
            split_url("https://h.example:8443/base/x"),
            Some(("h.example:8443".to_owned(), "/base/x".to_owned()))
        );
        assert_eq!(
            split_url("https://h.example"),
            Some(("h.example".to_owned(), "/".to_owned()))
        );
        assert_eq!(split_url("ftp://h.example"), None);
        assert_eq!(split_url("https://"), None);
    }

    #[test]
    fn rejects_bad_workspace_and_lakebase() {
        assert!(DataApiConfig::new("https://h.example", "short", LB).is_err());
        assert!(DataApiConfig::new("https://h.example", WS, "not-a-uuid").is_err());
        assert!(DataApiConfig::new("", WS, LB).is_err());
        assert!(DataApiConfig::new("not-a-url", WS, LB).is_err());
    }

    #[test]
    fn uuid_validation() {
        assert!(is_uuid(LB));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid("123e4567-e89b-12d3-a456-42661417400g"));
    }

    #[test]
    fn derives_region_from_huawei_endpoint() {
        let config =
            DataApiConfig::new("https://lakebase.cn-north-4.myhuaweicloud.com", WS, LB).unwrap();
        assert_eq!(config.region, "cn-north-4");
        // 自定义域名段数不足，推导不出区域（留空，执行时校验）。
        let custom = DataApiConfig::new("https://h.example/base/", WS, LB).unwrap();
        assert_eq!(custom.region, "");
    }

    #[test]
    fn derives_region_with_uuid_prefix_or_port() {
        // 新格式 endpoint 在域名前加 uuid 段，区域不在第二段。
        let prefixed = DataApiConfig::new(
            "https://550e8400-e29b-41d4-a716-446655440000.agentarts.cn-north-4.myhuaweicloud.com",
            WS,
            LB,
        )
        .unwrap();
        assert_eq!(prefixed.region, "cn-north-4");
        let port = DataApiConfig::new(
            "https://lakebase.ap-southeast-1.myhuaweicloud.com:8443",
            WS,
            LB,
        )
        .unwrap();
        assert_eq!(port.region, "ap-southeast-1");
    }

    #[test]
    fn with_region_overrides_and_requires_non_empty() {
        let config = DataApiConfig::with_region("https://h.example", WS, LB, "cn-east-3").unwrap();
        assert_eq!(config.region, "cn-east-3");
        assert!(DataApiConfig::with_region("https://h.example", WS, LB, "  ").is_err());
    }
}
