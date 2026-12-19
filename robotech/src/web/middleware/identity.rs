//! # 网关身份头签名校验
//!
//! 网关在验签通过后注入 `X-User-Id` / `X-Session-Id`。这两个头的语义是「我代表谁」，
//! 但**它们本身没有证明力**：谁能让请求到达服务端口，谁就能自己写一个
//! `X-User-Id: 1`，下游（`require_auth`、数据范围、审计）全部照单全收。
//!
//! 平台原先靠「服务端口只在受信内网」这一条假设兜底。本模块把这条假设变成可校验的
//! 东西：网关注入身份头的同时附一条 HMAC 签名，服务侧逐请求校验。
//!
//! ```text
//! 网关：验签 → 注入 X-User-Id / X-Session-Id
//!             → X-Identity-Timestamp = 秒级时间戳
//!             → X-Identity-Signature = HMAC-SHA256(key, 方法\n路径\n用户\n会话\n时间戳)
//! 服务：带身份头就必须带有效签名，否则拒绝（或降级为匿名，见 mode）
//! ```
//!
//! ## 三种模式
//!
//! * `off`：不校验，行为与历史一致。
//! * `audit`：签名不合法时**剥掉身份头**再放行——请求被当作匿名，而不是被当作
//!   「声称的那个用户」。记一条 warn。这是安全的降级方向：伪造者拿不到身份，
//!   正常流量也不中断。
//! * `enforce`：签名不合法直接 401。
//!
//! ## 为什么不是「没有身份头就拒绝」
//!
//! 身份头的**缺席**是合法状态：服务间机器调用（聚合拉取、内部导出）本来就不带身份，
//! 公开路由也是匿名。要拒绝的是「无凭据地声称自己是某人」。所以判据是
//! **带了身份头 ⇒ 必须带有效签名**，而不是「必须有身份头」。
//!
//! ## 签名覆盖什么
//!
//! 覆盖方法、路径、用户、会话、时间戳，窗口 ±60s。不覆盖请求体：身份不依赖请求体，
//! 把整段 body 读进来做摘要会让所有上传接口多一次全量拷贝。代价是同一路径同用户
//! 的请求在 60s 内可重放——但能重放的前提是已经能读到内网明文流量，那一层不是本
//! 模块要解决的问题。
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, warn};

/// 网关注入的用户身份头
pub const USER_ID_HEADER: &str = "X-User-Id";
/// 网关注入的会话身份头
pub const SESSION_ID_HEADER: &str = "X-Session-Id";
/// 身份签名时间戳（秒）
pub const IDENTITY_TIMESTAMP_HEADER: &str = "X-Identity-Timestamp";
/// 身份签名
pub const IDENTITY_SIGNATURE_HEADER: &str = "X-Identity-Signature";
/// 签名密钥的环境变量名（配置里没写时用它）
pub const IDENTITY_KEY_ENV: &str = "GATEWAY_IDENTITY_KEY";
/// 允许的时间偏移（秒），前后各 60s
pub const MAX_SKEW_SECS: u64 = 60;

/// # 身份校验模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IdentityMode {
    /// 不校验
    #[default]
    Off,
    /// 校验，失败则剥掉身份头并记日志（按匿名继续）
    Audit,
    /// 校验，失败直接 401
    Enforce,
}

/// # 身份校验配置
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct IdentityConfig {
    /// 校验模式（默认 `off`）
    #[serde(default)]
    pub mode: IdentityMode,
    /// 签名密钥（网关那一把）。留空则读 [`IDENTITY_KEY_ENV`]。
    #[serde(default)]
    pub key: Option<String>,
    /// 额外接受的密钥
    ///
    /// 内部机器调用（服务 → 服务）没法冒充用户，但确实需要一个可校验的来源：
    /// 它们用自己的 key 签，这里登记即可，不必与网关共用。滚动期两把共存，
    /// 迁移完删掉旧的一行。
    #[serde(default)]
    pub keys: Vec<String>,
}

impl IdentityConfig {
    /// 生效的密钥集合：`keys` + `key` + 环境变量，去重保序。
    pub fn effective_keys(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |value: String| {
            let value = value.trim().to_string();
            if !value.is_empty() && !out.contains(&value) {
                out.push(value);
            }
        };
        for key in &self.keys {
            push(key.clone());
        }
        if let Some(key) = self.key.as_ref() {
            push(key.clone());
        }
        if let Ok(key) = std::env::var(IDENTITY_KEY_ENV) {
            push(key);
        }
        out
    }
}

/// 进程内的生效策略，由 `setup_web_server` 写入。
static POLICY: OnceLock<IdentityPolicy> = OnceLock::new();

/// 生效策略
#[derive(Debug, Clone)]
pub struct IdentityPolicy {
    mode: IdentityMode,
    keys: Vec<String>,
}

impl IdentityPolicy {
    /// 当前模式
    pub fn mode(&self) -> IdentityMode {
        self.mode
    }
}

/// 写入生效策略（重复调用只认第一次）
pub fn init_identity_policy(config: &IdentityConfig) {
    let keys = config.effective_keys();
    if config.mode == IdentityMode::Enforce && keys.is_empty() {
        // 不静默放行：没有密钥时 `check_identity` 一律判失败，带身份头的请求全部 401。
        // 这里不 panic，是因为密钥只在部署环境里（env），本机开发跑同一份 toml 时
        // 不该起不来——本地请求本来也不带身份头，按匿名照常工作。
        error!(
            "web.identity.mode = enforce 但没有配置签名密钥：请设置环境变量 {IDENTITY_KEY_ENV}；             在此之前所有带身份头的请求都会 401"
        );
    }
    let _ = POLICY.set(IdentityPolicy {
        mode: config.mode,
        keys,
    });
}

fn policy() -> Option<&'static IdentityPolicy> {
    POLICY.get()
}

/// # 计算身份签名
///
/// 规范化串：`{方法}\n{路径}\n{用户}\n{会话}\n{时间戳}`。
/// 任何一段为空时保留空串占位，保证段数固定、不可能靠移动分隔符伪造等价串。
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

/// # 按当前时间签名
///
/// 网关侧用这个：时间戳与签名必须成对写入，分开取时间会跨秒不一致。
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

fn canonical(
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
    timestamp: u64,
) -> String {
    // 长度前缀：字段里出现分隔符也无法挪位拼出等价串（`sub`/`jti` 来自令牌，
    // 不假设它们的字符集）。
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

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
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

/// 校验结果
#[derive(Debug, PartialEq, Eq)]
pub enum IdentityCheck {
    /// 请求没带身份头，按匿名处理
    Anonymous,
    /// 签名有效
    Verified,
    /// 带了身份头但签名不合法
    Invalid(&'static str),
}

/// # 校验一个请求的身份头
pub fn check_identity(headers: &HeaderMap, method: &str, path: &str) -> IdentityCheck {
    check_identity_with(policy(), headers, method, path)
}

fn check_identity_with(
    policy: Option<&IdentityPolicy>,
    headers: &HeaderMap,
    method: &str,
    path: &str,
) -> IdentityCheck {
    let user_id = header_str(headers, USER_ID_HEADER);
    let session_id = header_str(headers, SESSION_ID_HEADER);
    if user_id.is_none() && session_id.is_none() {
        return IdentityCheck::Anonymous;
    }
    let Some(policy) = policy else {
        return IdentityCheck::Verified;
    };
    if policy.mode == IdentityMode::Off {
        return IdentityCheck::Verified;
    }
    if policy.keys.is_empty() {
        return IdentityCheck::Invalid("服务未配置身份签名密钥");
    }
    let Some(timestamp) = header_str(headers, IDENTITY_TIMESTAMP_HEADER).and_then(|v| v.parse::<u64>().ok())
    else {
        return IdentityCheck::Invalid("缺少 X-Identity-Timestamp");
    };
    let now = now_secs();
    if now.abs_diff(timestamp) > MAX_SKEW_SECS {
        return IdentityCheck::Invalid("身份签名时间戳超出允许窗口");
    }
    let Some(signature) = header_str(headers, IDENTITY_SIGNATURE_HEADER) else {
        return IdentityCheck::Invalid("缺少 X-Identity-Signature");
    };
    for key in &policy.keys {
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
            return IdentityCheck::Verified;
        }
    }
    IdentityCheck::Invalid("身份签名不匹配")
}

/// # 身份头签名校验中间件
///
/// 挂在业务中间件外侧（先于 `require_auth` 一类中间件执行）。
pub async fn identity_signature_middleware(mut request: Request<Body>, next: Next) -> Response {
    let mode = policy().map(|p| p.mode).unwrap_or(IdentityMode::Off);
    if mode == IdentityMode::Off {
        return next.run(request).await;
    }
    // 路径取 URI，不取 MatchedPath：签名由网关按原始路径算，
    // 网关不知道 axum 的模板；参数段也在 URI 里，正好一致。
    let method = request.method().as_str().to_string();
    let path = request.uri().path().to_string();
    match check_identity(request.headers(), &method, &path) {
        IdentityCheck::Anonymous | IdentityCheck::Verified => next.run(request).await,
        IdentityCheck::Invalid(reason) => match mode {
            IdentityMode::Enforce => {
                warn!(%method, %path, %reason, "身份头签名校验失败，拒绝");
                unauthorized(reason)
            }
            // 降级为匿名：剥掉身份头，别让下游把「伪造的声称」当成事实。
            _ => {
                warn!(%method, %path, %reason, "身份头签名校验失败，已降级为匿名");
                strip_identity_headers(request.headers_mut());
                next.run(request).await
            }
        },
    }
}

/// 剥掉身份相关请求头
pub fn strip_identity_headers(headers: &mut HeaderMap) {
    for name in [
        USER_ID_HEADER,
        SESSION_ID_HEADER,
        IDENTITY_TIMESTAMP_HEADER,
        IDENTITY_SIGNATURE_HEADER,
    ] {
        headers.remove(name);
    }
}

/// 写入身份签名（网关侧用同一套算法）
pub fn put_identity_signature(
    headers: &mut HeaderMap,
    key: &str,
    method: &str,
    path: &str,
    user_id: &str,
    session_id: &str,
) -> bool {
    let timestamp = now_secs();
    let Some(signature) = sign_identity(key, method, path, user_id, session_id, timestamp) else {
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

fn unauthorized(reason: &str) -> Response {
    let body = serde_json::json!({
        "code": "AUTH00001",
        "message": format!("身份头签名校验失败：{reason}"),
    });
    (StatusCode::UNAUTHORIZED, [(header::CONTENT_TYPE, "application/json")], body.to_string())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn policy(mode: IdentityMode, key: &str) -> IdentityPolicy {
        IdentityPolicy {
            mode,
            keys: vec![key.to_string()],
        }
    }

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
        assert_ne!(
            sig,
            sign_identity(key, "GET", "/adm/user/8", "7", "9", ts).unwrap(),
            "路径必须进签名"
        );
        assert_ne!(
            sig,
            sign_identity(key, "POST", "/adm/user", "7", "9", ts).unwrap(),
            "方法必须进签名"
        );
        assert_ne!(
            sig,
            sign_identity(key, "GET", "/adm/user", "8", "9", ts).unwrap(),
            "用户必须进签名"
        );
        assert_ne!(
            sig,
            sign_identity(key, "GET", "/adm/user", "7", "10", ts).unwrap(),
            "会话必须进签名"
        );
        assert_ne!(
            sig,
            sign_identity("k2", "GET", "/adm/user", "7", "9", ts).unwrap(),
            "密钥必须进签名"
        );
    }

    #[test]
    fn 合法签名通过_篡改签名失败() {
        let pol = policy(IdentityMode::Enforce, "k1");
        let ts = now_secs();
        let sig = sign_identity("k1", "GET", "/adm/user", "7", "9", ts).unwrap();
        let headers = headers_with("7", "9", ts, Some(&sig));
        assert_eq!(
            check_identity_with(Some(&pol), &headers, "GET", "/adm/user"),
            IdentityCheck::Verified
        );

        let headers = headers_with("7", "9", ts, Some("deadbeef"));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/adm/user"),
            IdentityCheck::Invalid(_)
        ));

        // 换路径即失效：拿 A 接口的签名去打 B 接口
        let headers = headers_with("7", "9", ts, Some(&sig));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/adm/menu"),
            IdentityCheck::Invalid(_)
        ));
    }

    #[test]
    fn 时间窗外的签名失效() {
        let pol = policy(IdentityMode::Enforce, "k1");
        let old = now_secs().saturating_sub(MAX_SKEW_SECS + 5);
        let sig = sign_identity("k1", "GET", "/a", "7", "9", old).unwrap();
        let headers = headers_with("7", "9", old, Some(&sig));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Invalid("身份签名时间戳超出允许窗口")
        ));
    }

    #[test]
    fn 缺签名与缺时间戳都失败() {
        let pol = policy(IdentityMode::Enforce, "k1");
        let headers = headers_with("7", "9", now_secs(), None);
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Invalid("缺少 X-Identity-Signature")
        ));
        let mut headers = HeaderMap::new();
        headers.insert(USER_ID_HEADER, HeaderValue::from_static("7"));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Invalid("缺少 X-Identity-Timestamp")
        ));
    }

    #[test]
    fn 未配密钥时按失败处理() {
        let mut pol = policy(IdentityMode::Enforce, "k1");
        pol.keys.clear();
        let headers = headers_with("7", "9", now_secs(), Some("aa"));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Invalid(_)
        ));
    }

    #[test]
    fn off_模式不校验() {
        let pol = IdentityPolicy {
            mode: IdentityMode::Off,
            keys: Vec::new(),
        };
        let headers = headers_with("7", "9", 1, None);
        assert_eq!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Verified
        );
    }

    #[test]
    fn 无身份头视为匿名() {
        let pol = policy(IdentityMode::Enforce, "k1");
        let headers = HeaderMap::new();
        assert_eq!(
            check_identity_with(Some(&pol), &headers, "GET", "/x"),
            IdentityCheck::Anonymous
        );
    }

    #[test]
    fn 只有会话头也算声称身份_必须签名() {
        let pol = policy(IdentityMode::Enforce, "k1");
        let mut headers = HeaderMap::new();
        headers.insert(SESSION_ID_HEADER, HeaderValue::from_static("9"));
        assert!(matches!(
            check_identity_with(Some(&pol), &headers, "GET", "/a"),
            IdentityCheck::Invalid(_)
        ));
    }

    #[test]
    fn 长度前缀消歧义() {
        assert_ne!(
            canonical("GET", "/a\nb", "1", "2", 3),
            canonical("GET", "/a", "b\n1", "2", 3)
        );
    }

    #[test]
    fn 剥头清空四个头() {
        let mut headers = headers_with("7", "9", 1, Some("ff"));
        strip_identity_headers(&mut headers);
        assert!(headers.get(USER_ID_HEADER).is_none());
        assert!(headers.get(SESSION_ID_HEADER).is_none());
        assert!(headers.get(IDENTITY_TIMESTAMP_HEADER).is_none());
        assert!(headers.get(IDENTITY_SIGNATURE_HEADER).is_none());
    }

    #[test]
    fn 常量时间比较行为正确() {
        assert!(eq_ct("abcd", "abcd"));
        assert!(!eq_ct("abcd", "abce"));
        assert!(!eq_ct("abcd", "abc"));
    }
}
