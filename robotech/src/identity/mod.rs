//! # 身份签名原语
//!
//! 网关与各服务共用同一套算法，但用途不同：
//!
//! * 网关（`gatex`）在转发前给 `X-User-Id` / `X-Session-Id` 附签名；
//! * 服务入站（`web::middleware::identity`）校验签名；
//! * 服务出站（`micro_svc::feign`）给内部调用附签名。
//!
//! 放在这里而不是 `web::middleware` 下，是因为 `web` 是 feature 门控模块，
//! 而 feign 客户端在不启用 `web` 的 `*-api` crate 里也要能签名。
use http::{HeaderMap, HeaderValue};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

/// 网关注入的用户身份头
pub const USER_ID_HEADER: &str = "X-User-Id";
/// 网关注入的会话身份头
pub const SESSION_ID_HEADER: &str = "X-Session-Id";
/// 身份签名时间戳（秒）
pub const IDENTITY_TIMESTAMP_HEADER: &str = "X-Identity-Timestamp";
/// 身份签名
pub const IDENTITY_SIGNATURE_HEADER: &str = "X-Identity-Signature";
/// 网关签名密钥的环境变量名
pub const IDENTITY_KEY_ENV: &str = "GATEWAY_IDENTITY_KEY";
/// 内部机器调用的签名密钥环境变量名
///
/// 服务之间互相调用时没有用户身份，但要证明「这条请求来自受信服务」。它们用
/// 自己的 key 签，接收方在 `[web.identity] keys-env` 里登记同一个变量名。
pub const INTERNAL_IDENTITY_KEY_ENV: &str = "INTERNAL_IDENTITY_KEY";
/// 允许的时间偏移（秒），前后各 60s
pub const MAX_SKEW_SECS: u64 = 60;

/// 校验结果
#[derive(Debug, PartialEq, Eq)]
pub enum SignatureCheck {
    /// 请求没带身份头，按匿名处理
    Anonymous,
    /// 签名有效
    Verified,
    /// 带了身份头但签名不合法
    Invalid(&'static str),
}

/// 规范化串：长度前缀拼接，字段里出现分隔符也无法挪位拼出等价串。
fn canonical(
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
    timestamp: u64,
) -> String {
    format!(
        "{}:{method}{}:{path}{}:{user_id}{}:{session_id}{timestamp}",
        method.len(),
        path.len(),
        user_id.len(),
        session_id.len(),
    )
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 当前秒级时间戳
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 常量时间比较
fn eq_ct(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 计算身份签名
pub fn sign_identity(
    key: &str,
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
    timestamp: u64,
) -> Option<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).ok()?;
    mac.update(canonical(method, path, user_id, session_id, timestamp).as_bytes());
    Some(hex(&mac.finalize().into_bytes()))
}

/// 按当前时间签名
///
/// 时间戳与签名必须成对写入，分开取时间会跨秒不一致。
pub fn sign_identity_now(
    key: &str,
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
) -> Option<(u64, String)> {
    let timestamp = now_secs();
    sign_identity(key, method, path, user_id, session_id, timestamp)
        .map(|signature| (timestamp, signature))
}

/// 从请求头取一段文本
pub fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// 按当前时间把签名写进请求头（覆盖旧的）
pub fn put_signature_headers(
    headers: &mut HeaderMap,
    key: &str,
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
) -> bool {
    let Some((timestamp, signature)) = sign_identity_now(key, method, path, user_id, session_id)
    else {
        return false;
    };
    let Ok(ts_value) = HeaderValue::from_str(&timestamp.to_string()) else {
        return false;
    };
    let Ok(sig_value) = HeaderValue::from_str(&signature) else {
        return false;
    };
    headers.insert(IDENTITY_TIMESTAMP_HEADER, ts_value);
    headers.insert(IDENTITY_SIGNATURE_HEADER, sig_value);
    true
}

/// # 校验请求头里的身份签名
///
/// 判据是「带了身份头 ⇒ 必须带有效签名」，而不是「必须有身份头」：身份头的缺席
/// 是合法状态（机器调用、公开路由）。`keys` 为可接受的密钥集合，任一匹配即通过。
pub fn verify_signature(
    keys: &[String],
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> SignatureCheck {
    let user_id = header_str(headers, USER_ID_HEADER);
    let session_id = header_str(headers, SESSION_ID_HEADER);
    if user_id.is_none() && session_id.is_none() {
        return SignatureCheck::Anonymous;
    }
    if keys.is_empty() {
        return SignatureCheck::Invalid("服务未配置身份签名密钥");
    }
    let Some(timestamp) = header_str(headers, IDENTITY_TIMESTAMP_HEADER)
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return SignatureCheck::Invalid("缺少 X-Identity-Timestamp");
    };
    if now_secs().abs_diff(timestamp) > MAX_SKEW_SECS {
        return SignatureCheck::Invalid("身份签名时间戳超出允许窗口");
    }
    let Some(signature) = header_str(headers, IDENTITY_SIGNATURE_HEADER) else {
        return SignatureCheck::Invalid("缺少 X-Identity-Signature");
    };
    for key in keys {
        let Some(expected) = sign_identity(
            key,
            method,
            path,
            user_id.unwrap_or_default(),
            session_id.unwrap_or_default(),
            timestamp,
        ) else {
            continue;
        };
        if eq_ct(&expected, signature) {
            return SignatureCheck::Verified;
        }
    }
    SignatureCheck::Invalid("身份签名不匹配")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(user: &str, session: &str, ts: u64, sig: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, HeaderValue::from_str(user).unwrap());
        if !session.is_empty() {
            headers.insert(SESSION_ID_HEADER, HeaderValue::from_str(session).unwrap());
        }
        headers.insert(
            IDENTITY_TIMESTAMP_HEADER,
            HeaderValue::from_str(&ts.to_string()).unwrap(),
        );
        if let Some(sig) = sig {
            headers.insert(IDENTITY_SIGNATURE_HEADER, HeaderValue::from_str(sig).unwrap());
        }
        headers
    }

    #[test]
    fn 签名对每一段都敏感() {
        let key = "k1";
        let ts = 1_700_000_000u64;
        let sig = sign_identity(key, "GET", "/adm/user", "7", "9", ts).unwrap();
        assert_ne!(sig, sign_identity(key, "GET", "/adm/user/8", "7", "9", ts).unwrap());
        assert_ne!(sig, sign_identity(key, "POST", "/adm/user", "7", "9", ts).unwrap());
        assert_ne!(sig, sign_identity(key, "GET", "/adm/user", "8", "9", ts).unwrap());
        assert_ne!(sig, sign_identity(key, "GET", "/adm/user", "7", "10", ts).unwrap());
        assert_ne!(sig, sign_identity("k2", "GET", "/adm/user", "7", "9", ts).unwrap());
    }

    #[test]
    fn 写出再校验能过() {
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, HeaderValue::from_static("7"));
        headers.insert(SESSION_ID_HEADER, HeaderValue::from_static("9"));
        assert!(put_signature_headers(&mut headers, "k1", "GET", "/adm/user", "7", "9"));
        assert_eq!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/adm/user"),
            SignatureCheck::Verified
        );
        assert!(matches!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/adm/menu"),
            SignatureCheck::Invalid(_)
        ));
        assert!(matches!(
            verify_signature(&["k2".to_string()], &headers, "GET", "/adm/user"),
            SignatureCheck::Invalid(_)
        ));
    }

    #[test]
    fn 内部调用用另一把密钥也能过() {
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, HeaderValue::from_static("0"));
        assert!(put_signature_headers(&mut headers, "internal", "GET", "/oss/file/preview/1.png", "0", ""));
        let keys = vec!["gateway".to_string(), "internal".to_string()];
        assert_eq!(
            verify_signature(&keys, &headers, "GET", "/oss/file/preview/1.png"),
            SignatureCheck::Verified
        );
    }

    #[test]
    fn 时间窗外的签名失效() {
        let old = now_secs().saturating_sub(MAX_SKEW_SECS + 5);
        let sig = sign_identity("k1", "GET", "/a", "7", "9", old).unwrap();
        let headers = headers_with("7", "9", old, Some(&sig));
        assert_eq!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/a"),
            SignatureCheck::Invalid("身份签名时间戳超出允许窗口")
        );
    }

    #[test]
    fn 缺签名缺时间戳都失败() {
        let headers = headers_with("7", "9", now_secs(), None);
        assert_eq!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/a"),
            SignatureCheck::Invalid("缺少 X-Identity-Signature")
        );
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, HeaderValue::from_static("7"));
        assert_eq!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/a"),
            SignatureCheck::Invalid("缺少 X-Identity-Timestamp")
        );
    }

    #[test]
    fn 无身份头是匿名() {
        assert_eq!(
            verify_signature(&["k1".to_string()], &HeaderMap::new(), "GET", "/x"),
            SignatureCheck::Anonymous
        );
    }

    #[test]
    fn 只有会话头也算声称身份() {
        let mut headers = HeaderMap::new();
        headers.insert(SESSION_ID_HEADER, HeaderValue::from_static("9"));
        assert!(matches!(
            verify_signature(&["k1".to_string()], &headers, "GET", "/a"),
            SignatureCheck::Invalid(_)
        ));
    }

    #[test]
    fn 没有密钥时一律失败() {
        let headers = headers_with("7", "9", now_secs(), Some("aa"));
        assert!(matches!(
            verify_signature(&[], &headers, "GET", "/a"),
            SignatureCheck::Invalid(_)
        ));
    }

    #[test]
    fn 长度前缀消歧义() {
        assert_ne!(
            canonical("GET", "/a\nb", "1", "2", 3),
            canonical("GET", "/a", "b\n1", "2", 3)
        );
    }
}
