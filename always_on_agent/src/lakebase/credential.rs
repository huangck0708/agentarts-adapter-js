//! 签名凭据解析（对齐知识库插件 `iam-auth.js` → agentarts-sdk `metadata.js`
//! 的 `createCredential()` 凭据链口径）。
//!
//! 凭据链（返回首个成功来源，逐请求解析、不缓存——委托临时凭据会过期）：
//! 1. 环境变量 `HUAWEICLOUD_SDK_AK` / `HUAWEICLOUD_SDK_SK`（可选
//!    `HUAWEICLOUD_SDK_SECURITY_TOKEN`）；
//! 2. profile 文件 `~/.huaweicloud/credentials`（INI，`[basic]` 段；路径可经
//!    `HUAWEICLOUD_SDK_CREDENTIALS_FILE` 覆盖）；
//! 3. 运行时元数据服务（委托/STS 临时凭据）：
//!    `GET http://169.254.169.254/v1/metadata/securitykey`（3s 超时），
//!    响应 `{access, secret, securitytoken, expires_at}`。元数据 HTTP 仅在
//!    `http` feature 下接入真实传输（[`UreqMetadataTransport`]），逻辑层经
//!    [`MetadataTransport`] 缝以 fake 覆盖测试。
//!
//! 本期凭据形态为 AK/SK（可选安全令牌）；SDK 的 OIDC（idpId/idTokenFile）分支
//! 不在 V11 签名所需范围内，未实现。

use crate::inbox::json::Json;
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const AK_ENV: &str = "HUAWEICLOUD_SDK_AK";
pub const SK_ENV: &str = "HUAWEICLOUD_SDK_SK";
pub const STS_ENV: &str = "HUAWEICLOUD_SDK_SECURITY_TOKEN";
/// profile 文件路径覆盖变量（对齐 SDK `HUAWEICLOUD_SDK_CREDENTIALS_FILE`）。
pub const CREDENTIALS_FILE_ENV: &str = "HUAWEICLOUD_SDK_CREDENTIALS_FILE";
/// 运行时元数据服务基址（委托临时凭据）。
pub const METADATA_ENDPOINT: &str = "http://169.254.169.254";
/// 元数据临时凭据路径。
pub const METADATA_SECURITY_KEY_PATH: &str = "v1/metadata/securitykey";
/// 元数据请求超时（毫秒，对齐 SDK `DEFAULT_TIMEOUT_MS`）。
pub const METADATA_TIMEOUT_MS: u64 = 3000;

/// 一对签名凭据（可选临时安全令牌）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub access_key: String,
    pub secret_key: String,
    pub security_token: Option<String>,
}

/// 凭据解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    Missing(String),
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(detail) => write!(
                f,
                "signing credentials unavailable via {AK_ENV}/{SK_ENV} (or the SDK credential chain): {detail}"
            ),
        }
    }
}

impl std::error::Error for CredentialError {}

/// 凭据来源缝：逐请求解析，不缓存。
pub trait CredentialProvider: Send + Sync {
    fn resolve(&self) -> Result<Credential, CredentialError>;
}

/// 环境变量来源：读取 `HUAWEICLOUD_SDK_*`。
#[derive(Debug, Default, Clone, Copy)]
pub struct EnvCredentialProvider;

impl CredentialProvider for EnvCredentialProvider {
    fn resolve(&self) -> Result<Credential, CredentialError> {
        let access_key = env::var(AK_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CredentialError::Missing(format!("{AK_ENV} is not set")))?;
        let secret_key = env::var(SK_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CredentialError::Missing(format!("{SK_ENV} is not set")))?;
        let security_token = env::var(STS_ENV).ok().filter(|value| !value.is_empty());
        Ok(Credential {
            access_key,
            secret_key,
            security_token,
        })
    }
}

/// 固定凭据来源（测试与显式注入用）。
#[derive(Debug, Clone)]
pub struct StaticCredentialProvider(pub Credential);

impl CredentialProvider for StaticCredentialProvider {
    fn resolve(&self) -> Result<Credential, CredentialError> {
        Ok(self.0.clone())
    }
}

/// profile 文件来源：`~/.huaweicloud/credentials`（INI，`[basic]` 段）。
/// 路径可经 `HUAWEICLOUD_SDK_CREDENTIALS_FILE` 覆盖（对齐 SDK）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ProfileCredentialProvider;

impl ProfileCredentialProvider {
    /// 凭据文件路径：覆盖变量优先，否则 `~/.huaweicloud/credentials`。
    pub fn credentials_file_path() -> PathBuf {
        if let Some(custom) = env::var(CREDENTIALS_FILE_ENV)
            .ok()
            .filter(|value| !value.is_empty())
        {
            return PathBuf::from(custom);
        }
        home_dir().join(".huaweicloud").join("credentials")
    }

    /// 从指定路径读取并解析（纯文件 IO + 解析，便于无环境变量测试）。
    fn resolve_from_path(path: &Path) -> Result<Credential, CredentialError> {
        let content = fs::read_to_string(path).map_err(|_| {
            CredentialError::Missing(format!(
                "credentials file '{}' does not exist",
                path.display()
            ))
        })?;
        credential_from_ini(&content, &path.display().to_string())
    }
}

impl CredentialProvider for ProfileCredentialProvider {
    fn resolve(&self) -> Result<Credential, CredentialError> {
        Self::resolve_from_path(&Self::credentials_file_path())
    }
}

/// 纯逻辑：从 INI 文本提取 `[basic]` 段的 ak/sk（可选 security_token）。
fn credential_from_ini(content: &str, path_display: &str) -> Result<Credential, CredentialError> {
    let profiles = parse_ini(content);
    let basic = profiles.get("basic").ok_or_else(|| {
        CredentialError::Missing(format!(
            "credential type 'basic' does not exist in credentials file '{path_display}'"
        ))
    })?;
    let ak = basic.get("ak").filter(|value| !value.is_empty());
    let sk = basic.get("sk").filter(|value| !value.is_empty());
    match (ak, sk) {
        (Some(access_key), Some(secret_key)) => Ok(Credential {
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            security_token: basic
                .get("security_token")
                .filter(|value| !value.is_empty())
                .cloned(),
        }),
        _ => Err(CredentialError::Missing(format!(
            "ak&sk does not exist in credentials file '{path_display}'"
        ))),
    }
}

/// 最小 INI 解析（对齐 SDK `parseIni` / configparser 语义）：按行 trim，跳过空行与
/// `#`/`;` 注释；`[section]` 起段；段内首个 `=` 或 `:` 分隔键值（键非空），两侧 trim。
fn parse_ini(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut result: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut section: Option<String> = None;
    for raw in content.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.len() >= 3 && line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_owned();
            result.entry(name.clone()).or_default();
            section = Some(name);
            continue;
        }
        let separator = line.find(['=', ':']).filter(|&index| index > 0);
        if let (Some(index), Some(name)) = (separator, section.as_ref()) {
            let key = line[..index].trim().to_owned();
            let value = line[index + 1..].trim().to_owned();
            if let Some(fields) = result.get_mut(name) {
                fields.insert(key, value);
            }
        }
    }
    result
}

/// 用户主目录（无新增依赖）：Windows 取 `USERPROFILE`，其余取 `HOME`；缺省退回当前目录。
fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let key = "USERPROFILE";
    #[cfg(not(windows))]
    let key = "HOME";
    match env::var(key) {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("."),
    }
}

/// 元数据 HTTP 缝：GET 一个 URL，返回 `(status, body)`；失败以字符串描述。
/// 真实传输（[`UreqMetadataTransport`]）仅在 `http` feature 下编译；测试用 fake。
pub trait MetadataTransport: Send + Sync {
    fn get(&self, url: &str, timeout_ms: u64) -> Result<(u16, String), String>;
}

/// 元数据委托/STS 来源：运行时实例元数据服务返回的临时凭据（逐请求解析、不缓存）。
pub struct MetadataCredentialProvider<T: MetadataTransport> {
    transport: T,
    url: String,
    timeout_ms: u64,
}

impl<T: MetadataTransport> MetadataCredentialProvider<T> {
    /// 以默认元数据 URL 与 3s 超时构造。
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            url: format!("{METADATA_ENDPOINT}/{METADATA_SECURITY_KEY_PATH}"),
            timeout_ms: METADATA_TIMEOUT_MS,
        }
    }

    /// 覆盖元数据 URL（测试或自定义 IMDS 用）。
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }
}

impl<T: MetadataTransport> CredentialProvider for MetadataCredentialProvider<T> {
    fn resolve(&self) -> Result<Credential, CredentialError> {
        let (status, body) = self
            .transport
            .get(&self.url, self.timeout_ms)
            .map_err(|error| {
                CredentialError::Missing(format!("failed to connect to metadata service: {error}"))
            })?;
        if status >= 300 {
            return Err(CredentialError::Missing(format!(
                "metadata service returned status {status}"
            )));
        }
        credential_from_metadata(&body)
    }
}

/// 纯逻辑：解析元数据响应 `{access, secret, securitytoken, expires_at}`。
/// `expires_at` 仅记录于 SDK 日志，凭据逐请求解析故此处不做过期校验。
fn credential_from_metadata(body: &str) -> Result<Credential, CredentialError> {
    let json = Json::parse(body.as_bytes()).map_err(|error| {
        CredentialError::Missing(format!("malformed metadata response: {error}"))
    })?;
    let access = json
        .str_field("access")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CredentialError::Missing("metadata response missing 'access'".to_owned()))?;
    let secret = json
        .str_field("secret")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CredentialError::Missing("metadata response missing 'secret'".to_owned()))?;
    let security_token = json
        .str_field("securitytoken")
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Ok(Credential {
        access_key: access.to_owned(),
        secret_key: secret.to_owned(),
        security_token,
    })
}

/// 基于 `ureq` 的元数据真实传输。仅在 `http` feature 下编译。
#[cfg(feature = "http")]
pub struct UreqMetadataTransport;

#[cfg(feature = "http")]
impl MetadataTransport for UreqMetadataTransport {
    fn get(&self, url: &str, timeout_ms: u64) -> Result<(u16, String), String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_millis(timeout_ms))
            .build();
        // ureq 把非 2xx 作为 Err(Status) 返回；这里还原为 (status, body) 交由上层判定。
        match agent.get(url).call() {
            Ok(response) => {
                let status = response.status();
                let body = response.into_string().map_err(|error| error.to_string())?;
                Ok((status, body))
            }
            Err(ureq::Error::Status(code, response)) => {
                Ok((code, response.into_string().unwrap_or_default()))
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

/// 凭据链：按序返回首个成功来源（对齐 SDK `createCredential`：env → profile → 元数据）。
/// 全部失败时返回最后一个错误。
pub struct CredentialProviderChain {
    providers: Vec<Arc<dyn CredentialProvider>>,
}

impl CredentialProviderChain {
    pub fn new(providers: Vec<Arc<dyn CredentialProvider>>) -> Self {
        Self { providers }
    }

    /// 默认链：env → profile →（`http` feature 下）元数据委托/STS。
    /// 无 `http` feature 时元数据来源不可用，链止于 profile。
    pub fn default_chain() -> Self {
        #[cfg_attr(not(feature = "http"), allow(unused_mut))]
        let mut providers: Vec<Arc<dyn CredentialProvider>> = vec![
            Arc::new(EnvCredentialProvider),
            Arc::new(ProfileCredentialProvider),
        ];
        #[cfg(feature = "http")]
        providers.push(Arc::new(MetadataCredentialProvider::new(
            UreqMetadataTransport,
        )));
        Self::new(providers)
    }
}

impl CredentialProvider for CredentialProviderChain {
    fn resolve(&self) -> Result<Credential, CredentialError> {
        let mut last: Option<CredentialError> = None;
        for provider in &self.providers {
            match provider.resolve() {
                Ok(credential) => return Ok(credential),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| {
            CredentialError::Missing("no credential provider configured".to_owned())
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_provider_returns_credential() {
        let provider = StaticCredentialProvider(Credential {
            access_key: "ak".into(),
            secret_key: "sk".into(),
            security_token: Some("sts".into()),
        });
        let credential = provider.resolve().unwrap();
        assert_eq!(credential.access_key, "ak");
        assert_eq!(credential.security_token.as_deref(), Some("sts"));
    }

    #[test]
    fn parse_ini_sections_comments_and_separators() {
        let content = "# comment\n; another\n[basic]\nak = AK123\nsk: SK456\nsecurity_token = TOK\n[other]\nak = NOPE\n";
        let profiles = parse_ini(content);
        let basic = profiles.get("basic").unwrap();
        assert_eq!(basic.get("ak").unwrap(), "AK123");
        assert_eq!(basic.get("sk").unwrap(), "SK456");
        assert_eq!(basic.get("security_token").unwrap(), "TOK");
        assert_eq!(profiles.get("other").unwrap().get("ak").unwrap(), "NOPE");
        // 段前的键被忽略；空段名不建段。
        assert!(!parse_ini("ak = orphan\n[]\nx = 1\n").contains_key("basic"));
    }

    #[test]
    fn credential_from_ini_basic_with_token() {
        let content = "[basic]\nak = AK\nsk = SK\nsecurity_token = STS\n";
        let credential = credential_from_ini(content, "mem").unwrap();
        assert_eq!(credential.access_key, "AK");
        assert_eq!(credential.secret_key, "SK");
        assert_eq!(credential.security_token.as_deref(), Some("STS"));
    }

    #[test]
    fn credential_from_ini_without_token_and_errors() {
        let credential = credential_from_ini("[basic]\nak=AK\nsk=SK\n", "mem").unwrap();
        assert_eq!(credential.security_token, None);
        // 无 basic 段。
        assert!(credential_from_ini("[other]\nak=AK\nsk=SK\n", "mem").is_err());
        // basic 段缺 ak/sk。
        assert!(credential_from_ini("[basic]\nak=AK\n", "mem").is_err());
        // 空值视为缺失。
        assert!(credential_from_ini("[basic]\nak=\nsk=SK\n", "mem").is_err());
    }

    #[test]
    fn profile_provider_reads_temp_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("aoa-cred-{}.ini", std::process::id()));
        fs::write(
            &path,
            "[basic]\nak = FILEAK\nsk = FILESK\nsecurity_token = FILESTS\n",
        )
        .unwrap();
        let credential = ProfileCredentialProvider::resolve_from_path(&path).unwrap();
        fs::remove_file(&path).ok();
        assert_eq!(credential.access_key, "FILEAK");
        assert_eq!(credential.secret_key, "FILESK");
        assert_eq!(credential.security_token.as_deref(), Some("FILESTS"));
        // 不存在的文件报错。
        assert!(
            ProfileCredentialProvider::resolve_from_path(Path::new("/nonexistent/aoa/credentials"))
                .is_err()
        );
    }

    #[test]
    fn credential_from_metadata_fields() {
        let body = r#"{"access":"MAK","secret":"MSK","securitytoken":"MTOK","expires_at":"2026-12-23T02:00:00Z"}"#;
        let credential = credential_from_metadata(body).unwrap();
        assert_eq!(credential.access_key, "MAK");
        assert_eq!(credential.secret_key, "MSK");
        assert_eq!(credential.security_token.as_deref(), Some("MTOK"));
        // securitytoken 可选。
        let no_token = credential_from_metadata(r#"{"access":"A","secret":"S"}"#).unwrap();
        assert_eq!(no_token.security_token, None);
        // 缺字段 / 非法 JSON 报错。
        assert!(credential_from_metadata(r#"{"secret":"S"}"#).is_err());
        assert!(credential_from_metadata("not json").is_err());
    }

    struct FakeMetadataTransport {
        response: Result<(u16, String), String>,
    }

    impl MetadataTransport for FakeMetadataTransport {
        fn get(&self, _url: &str, _timeout_ms: u64) -> Result<(u16, String), String> {
            self.response.clone()
        }
    }

    #[test]
    fn metadata_provider_success_status_and_transport_errors() {
        let ok = MetadataCredentialProvider::new(FakeMetadataTransport {
            response: Ok((
                200,
                r#"{"access":"A","secret":"S","securitytoken":"T"}"#.to_owned(),
            )),
        });
        let credential = ok.resolve().unwrap();
        assert_eq!(credential.access_key, "A");
        assert_eq!(credential.security_token.as_deref(), Some("T"));
        // 非 2xx。
        let bad_status = MetadataCredentialProvider::new(FakeMetadataTransport {
            response: Ok((500, "oops".to_owned())),
        });
        assert!(bad_status.resolve().is_err());
        // 传输失败。
        let transport_err = MetadataCredentialProvider::new(FakeMetadataTransport {
            response: Err("connection refused".to_owned()),
        });
        assert!(transport_err.resolve().is_err());
    }

    /// 失败来源（用于链测试）。
    struct FailingProvider(&'static str);

    impl CredentialProvider for FailingProvider {
        fn resolve(&self) -> Result<Credential, CredentialError> {
            Err(CredentialError::Missing(self.0.to_owned()))
        }
    }

    fn fixed(ak: &str) -> Arc<dyn CredentialProvider> {
        Arc::new(StaticCredentialProvider(Credential {
            access_key: ak.to_owned(),
            secret_key: "sk".to_owned(),
            security_token: None,
        }))
    }

    #[test]
    fn chain_returns_first_success_and_falls_through() {
        // 首个成功即返回。
        let chain = CredentialProviderChain::new(vec![fixed("FIRST"), fixed("SECOND")]);
        assert_eq!(chain.resolve().unwrap().access_key, "FIRST");
        // 跳过失败来源。
        let chain = CredentialProviderChain::new(vec![
            Arc::new(FailingProvider("env missing")),
            fixed("PROFILE"),
        ]);
        assert_eq!(chain.resolve().unwrap().access_key, "PROFILE");
        // 全失败返回最后一个错误。
        let chain = CredentialProviderChain::new(vec![
            Arc::new(FailingProvider("first")),
            Arc::new(FailingProvider("last")),
        ]);
        let error = chain.resolve().unwrap_err();
        assert!(error.to_string().contains("last"));
        // 空链报错。
        assert!(CredentialProviderChain::new(vec![]).resolve().is_err());
    }
}
