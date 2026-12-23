//! 华为云 V11-HMAC-SHA256 请求签名（复刻 `@huaweicloud/agentarts-sdk`
//! `dist/sdk/utils/signer-v11.js` 的 `V11Signer.sign`，供 LakeBase Data API
//! 数据面通道使用；与记忆库数据面同一签名口径）。
//!
//! 算法（与 SDK 逐字节对齐，见本文件末尾对拍向量）：
//! 1. 头部注入 `host`、`x-sdk-content-sha256 = UNSIGNED-PAYLOAD`、
//!    `x-sdk-date = YYYYMMDDTHHmmssZ`，连同调用方头部（`content-type`、
//!    可选 `X-Security-Token`）一起参与签名。**不签名请求体**（payload 行恒为
//!    字面量 `UNSIGNED-PAYLOAD`），**不签名 query**（canonical query 行为空）。
//! 2. canonicalURI：先百分号解码路径，再逐段 RFC3986 编码、`/` 连接，非空且
//!    末尾无 `/` 时补 `/`。
//! 3. 头部键小写升序；signedHeaders 以 `;` 连接；canonicalHeaders 每行
//!    `lower(key):trim(value)\n`（值做 trim，与 SDK 一致）。
//! 4. canonicalRequest = method\n URI\n（空 query 行）\n canonicalHeaders\n
//!    signedHeaders\n UNSIGNED-PAYLOAD。
//! 5. credentialScope = `YYYYMMDD/{region}/apic`（date 取 sdk_date 前 8 位）。
//! 6. stringToSign = `V11-HMAC-SHA256\n` + sdk_date + `\n` + credentialScope +
//!    `\n` + sha256hex(canonicalRequest)。
//! 7. 派生密钥 realUseSecret = HKDF(salt=AK, ikm=SK, info=credentialScope, 32B)
//!    的**十六进制字符串**；signature = hmac_sha256_hex(key=utf8(realUseSecret),
//!    stringToSign)（密钥是该 hex 字符串的 UTF-8 字节，而非原始派生字节）。
//! 8. Authorization = `V11-HMAC-SHA256 Credential={AK}/{credentialScope},
//!    SignedHeaders={...}, Signature={...}`。
//!
//! 有临时安全令牌（委托/STS）时调用方在 `extra_headers` 传入 `X-Security-Token`，
//! 它会自动纳入签名头部。region 为 V11 必填（credentialScope 组成部分）。

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::SystemTime;

const ALGORITHM: &str = "V11-HMAC-SHA256";
const APIC: &str = "apic";
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

type HmacSha256 = Hmac<Sha256>;

/// 签名所需的请求要素。`host`/`path` 由调用方从 endpoint URL 拆出；`sdk_date`
/// 由 [`format_sdk_date`] 生成（测试可注入固定值）；`region` 为 V11 必填。
/// V11 不签名 query 与 body，故二者不在入参中。
pub struct SignRequest<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub region: &'a str,
    /// 调用方附加头部（如 `content-type`、`X-Security-Token`）。不要在此重复
    /// 传入 `host`/`x-sdk-date`/`x-sdk-content-sha256`，由签名器统一注入。
    pub extra_headers: &'a [(String, String)],
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub sdk_date: &'a str,
}

/// 签名结果：可直接随请求发送的完整头部集合（含 `Authorization`、`host`、
/// `x-sdk-date`、`x-sdk-content-sha256` 与调用方附加头部）。
pub struct SignedHeaders {
    pub headers: Vec<(String, String)>,
    pub authorization: String,
    pub signed_header_names: String,
}

/// 计算 V11 签名并返回完整头部集合。
pub fn sign(request: &SignRequest<'_>) -> SignedHeaders {
    // 汇总参与签名的头部（保留原始大小写键；排序与规范化时按小写）。
    let mut all: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in request.extra_headers {
        all.insert(key.clone(), value.clone());
    }
    if !all.keys().any(|k| k.eq_ignore_ascii_case("content-type")) {
        all.insert("content-type".to_owned(), "application/json".to_owned());
    }
    all.insert(
        "x-sdk-content-sha256".to_owned(),
        UNSIGNED_PAYLOAD.to_owned(),
    );
    all.insert("x-sdk-date".to_owned(), request.sdk_date.to_owned());
    all.insert("host".to_owned(), request.host.to_owned());

    // 按小写键升序（ASCII 头部下等价于字节序）。
    let mut sorted: Vec<(&String, &String)> = all.iter().collect();
    sorted.sort_by_key(|(key, _)| key.to_lowercase());

    let signed_header_names = sorted
        .iter()
        .map(|(key, _)| key.to_lowercase())
        .collect::<Vec<_>>()
        .join(";");
    let mut canonical_headers = String::new();
    for (key, value) in &sorted {
        canonical_headers.push_str(&key.to_lowercase());
        canonical_headers.push(':');
        canonical_headers.push_str(value.trim());
        canonical_headers.push('\n');
    }

    let canonical_uri = canonical_uri(request.path);
    // 数据面网关不把 query 纳入 V11 canonical request：query 行恒为空。
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        request.method.to_uppercase(),
        canonical_uri,
        "",
        canonical_headers,
        signed_header_names,
        UNSIGNED_PAYLOAD
    );

    let date8 = request.sdk_date.get(..8).unwrap_or(request.sdk_date);
    let credential_scope = format!("{}/{}/{}", date8, request.region, APIC);
    let string_to_sign = format!(
        "{}\n{}\n{}\n{}",
        ALGORITHM,
        request.sdk_date,
        credential_scope,
        sha256_hex(canonical_request.as_bytes())
    );

    let real_use_secret =
        derive_signing_key_hex(request.access_key, request.secret_key, &credential_scope);
    // 密钥是派生密钥 hex 字符串的 UTF-8 字节（与 SDK 一致），不是原始派生字节。
    let signature = hmac_sha256_hex(real_use_secret.as_bytes(), string_to_sign.as_bytes());
    let authorization = format!(
        "{} Credential={}/{}, SignedHeaders={}, Signature={}",
        ALGORITHM, request.access_key, credential_scope, signed_header_names, signature
    );

    let mut headers: Vec<(String, String)> = all
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    headers.push(("Authorization".to_owned(), authorization.clone()));
    SignedHeaders {
        headers,
        authorization,
        signed_header_names,
    }
}

/// canonicalURI：先百分号解码，再逐段编码、`/` 连接，非空且末尾无 `/` 时补 `/`
/// （与 SDK `_canonicalUri` 一致）。
fn canonical_uri(path: &str) -> String {
    let decoded = percent_decode(path);
    let encoded = decoded
        .split('/')
        .map(url_encode)
        .collect::<Vec<_>>()
        .join("/");
    if encoded.is_empty() || encoded.ends_with('/') {
        encoded
    } else {
        format!("{encoded}/")
    }
}

/// 百分号解码（等价 `decodeURIComponent`）：`%XX` 还原为字节后按 UTF-8 解释，
/// 非法序列原样保留。
fn percent_decode(input: &str) -> String {
    fn hex_val(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(h), Some(l)) => Some(h * 16 + l),
                _ => None,
            }
        } else {
            None
        };
        if let Some(byte) = decoded {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// RFC3986 百分号编码：未保留字符 `A-Za-z0-9-_.~` 原样，其余按 UTF-8 字节 `%XX`
/// （大写）。等价 SDK `v11UrlEncode`（`encodeURIComponent` 再编码 `!'()*`）。
fn url_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for &byte in input.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    to_hex(&hasher.finalize())
}

fn hmac_sha256_bytes(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    to_hex(&hmac_sha256_bytes(key, message))
}

/// HKDF(SHA-256) 派生签名密钥并返回其十六进制字符串（与 SDK `_hkdf` + `_getRealUseSecret`
/// 一致）：salt=AK、ikm=SK、info=credentialScope、输出 32 字节。
/// extract: prk = HMAC(salt, ikm)；expand: T(i)=HMAC(prk, T(i-1)||info||[i])，
/// 取前 32 字节（即 T(1)）转 hex。
fn derive_signing_key_hex(access_key: &str, secret_key: &str, credential_scope: &str) -> String {
    let prk = hmac_sha256_bytes(access_key.as_bytes(), secret_key.as_bytes());
    let info = credential_scope.as_bytes();
    let mut t: Vec<u8> = Vec::new();
    let mut okm: Vec<u8> = Vec::new();
    let rounds = (32 + 32) / 32; // length=32 → 2 轮
    for i in 1..=rounds {
        let mut msg = t.clone();
        msg.extend_from_slice(info);
        msg.push(i as u8);
        t = hmac_sha256_bytes(&prk, &msg);
        okm.extend_from_slice(&t);
    }
    to_hex(&okm[..32])
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 把时间格式化为 SDK 日期 `YYYYMMDDTHHmmssZ`（UTC，秒精度）。
pub fn format_sdk_date(time: SystemTime) -> String {
    let rfc = super::time::format_rfc3339(time);
    let base = rfc.trim_end_matches('Z');
    let base = base.split('.').next().unwrap_or(base);
    let compact: String = base.chars().filter(|c| !matches!(c, '-' | ':')).collect();
    format!("{compact}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    const AK: &str = "AKTESTEXAMPLE";
    const SK: &str = "SKTESTEXAMPLEsecret";
    const REGION: &str = "cn-north-4";
    const HOST: &str = "lakebase.cn-north-4.myhuaweicloud.com";
    const PATH: &str = "/v2/workspaces/ws-123/lakebases/lb-456/execute";
    const DATE: &str = "20261223T010203Z";

    // 向量由 @huaweicloud/agentarts-sdk V11Signer.sign 实跑生成（node，固定时间戳）。
    #[test]
    fn matches_v11_vector_minimal() {
        let signed = sign(&SignRequest {
            method: "POST",
            host: HOST,
            path: PATH,
            region: REGION,
            extra_headers: &[("content-type".to_owned(), "application/json".to_owned())],
            access_key: AK,
            secret_key: SK,
            sdk_date: DATE,
        });
        assert_eq!(
            signed.signed_header_names,
            "content-type;host;x-sdk-content-sha256;x-sdk-date"
        );
        assert_eq!(
            signed.authorization,
            "V11-HMAC-SHA256 Credential=AKTESTEXAMPLE/20261223/cn-north-4/apic, SignedHeaders=content-type;host;x-sdk-content-sha256;x-sdk-date, Signature=ea5650173612586a755cc3e50d90213882d2f7cb4f72e4a92d2c3e7c693b17ce"
        );
    }

    #[test]
    fn matches_v11_vector_sts() {
        let signed = sign(&SignRequest {
            method: "POST",
            host: HOST,
            path: PATH,
            region: REGION,
            extra_headers: &[
                ("content-type".to_owned(), "application/json".to_owned()),
                ("X-Security-Token".to_owned(), "STS-TOKEN-abc".to_owned()),
            ],
            access_key: AK,
            secret_key: SK,
            sdk_date: DATE,
        });
        assert_eq!(
            signed.signed_header_names,
            "content-type;host;x-sdk-content-sha256;x-sdk-date;x-security-token"
        );
        assert_eq!(
            signed.authorization,
            "V11-HMAC-SHA256 Credential=AKTESTEXAMPLE/20261223/cn-north-4/apic, SignedHeaders=content-type;host;x-sdk-content-sha256;x-sdk-date;x-security-token, Signature=d79f155812363b1570443b639ca2e3d4c1736a74d38376c09812b601fbf94e99"
        );
    }

    #[test]
    fn matches_v11_vector_unicode_path() {
        let signed = sign(&SignRequest {
            method: "POST",
            host: HOST,
            path: "/v2/workspaces/ws-123/lakebases/lb-456/中文 path",
            region: REGION,
            extra_headers: &[
                ("content-type".to_owned(), "application/json".to_owned()),
                ("X-Security-Token".to_owned(), "STS-TOKEN-abc".to_owned()),
            ],
            access_key: AK,
            secret_key: SK,
            sdk_date: DATE,
        });
        assert_eq!(
            signed.authorization,
            "V11-HMAC-SHA256 Credential=AKTESTEXAMPLE/20261223/cn-north-4/apic, SignedHeaders=content-type;host;x-sdk-content-sha256;x-sdk-date;x-security-token, Signature=a0e4aa74b9cdaa99099890f2b9f6997beadc4508e7fd7ccb9806a7b7dbac5abd"
        );
    }

    #[test]
    fn derive_signing_key_matches_sdk() {
        assert_eq!(
            derive_signing_key_hex(AK, SK, "20261223/cn-north-4/apic"),
            "974a4426c1b70413a394aad3fb7f2c5fe372fa2a11f6af295ebff3ec13418416"
        );
    }

    #[test]
    fn url_encode_rfc3986() {
        assert_eq!(url_encode("abcXYZ019-_.~"), "abcXYZ019-_.~");
        assert_eq!(url_encode("a b/c"), "a%20b%2Fc");
        assert_eq!(url_encode("中文"), "%E4%B8%AD%E6%96%87");
        assert_eq!(url_encode("!'()*"), "%21%27%28%29%2A");
        assert_eq!(url_encode(""), "");
    }

    #[test]
    fn canonical_uri_decodes_then_encodes_and_appends_slash() {
        assert_eq!(
            canonical_uri(PATH),
            "/v2/workspaces/ws-123/lakebases/lb-456/execute/"
        );
        assert_eq!(canonical_uri("/a/"), "/a/");
        assert_eq!(canonical_uri(""), "");
        // 已百分号编码的路径先解码再编码（幂等）。
        assert_eq!(
            canonical_uri("/a/%E4%B8%AD%E6%96%87"),
            "/a/%E4%B8%AD%E6%96%87/"
        );
    }

    #[test]
    fn sdk_date_format() {
        let time = super::super::time::parse_rfc3339("2026-12-23T01:02:03Z").unwrap();
        assert_eq!(format_sdk_date(time), "20261223T010203Z");
        let frac = super::super::time::parse_rfc3339("2026-12-23T01:02:03.123456Z").unwrap();
        assert_eq!(format_sdk_date(frac), "20261223T010203Z");
    }

    #[test]
    fn payload_is_unsigned_and_query_excluded() {
        let signed = sign(&SignRequest {
            method: "POST",
            host: HOST,
            path: PATH,
            region: REGION,
            extra_headers: &[("content-type".to_owned(), "application/json".to_owned())],
            access_key: AK,
            secret_key: SK,
            sdk_date: DATE,
        });
        let content_sha = signed
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-sdk-content-sha256"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(content_sha, "UNSIGNED-PAYLOAD");
    }
}
