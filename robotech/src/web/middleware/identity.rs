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
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use tracing::{error, warn};

// 算法与请求头常量统一放在 `crate::identity`：feign 客户端（不带 `web` feature）
// 也要能签，两处各写一份必然漂移。
pub use crate::identity::{
    IDENTITY_KEY_ENV, IDENTITY_SIGNATURE_HEADER, IDENTITY_TIMESTAMP_HEADER,
    INTERNAL_IDENTITY_KEY_ENV, MAX_SKEW_SECS, SESSION_ID_HEADER, USER_ID_HEADER, header_str,
    now_secs, put_signature_headers, sign_identity, sign_identity_now, verify_signature,
};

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
    /// 额外接受的密钥所在的环境变量名
    ///
    /// 密钥不进 toml：机器调用的 key 只存在于部署环境，配置里只登记变量名。
    /// 与 `key`（变量 [`IDENTITY_KEY_ENV`]）等价，但可以登记多个。
    #[serde(default)]
    pub keys_env: Vec<String>,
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
        for name in &self.keys_env {
            if let Ok(key) = std::env::var(name) {
                push(key);
            }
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

/// 校验结果（`crate::identity` 的原语，别名保留旧路径）
pub type IdentityCheck = crate::identity::SignatureCheck;
use crate::identity::SignatureCheck;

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
    let Some(policy) = policy else {
        // 没初始化策略时退化为旧行为：不校验。`setup_web_server` 一定会初始化，
        // 走到这里说明调用方绕过了框架装配。
        return SignatureCheck::Anonymous;
    };
    if policy.mode == IdentityMode::Off {
        return SignatureCheck::Anonymous;
    }
    verify_signature(&policy.keys, headers, method, path)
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
    put_signature_headers(headers, key, method, path, user_id, session_id)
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
            IdentityCheck::Anonymous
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
    fn 剥头清空四个头() {
        let mut headers = headers_with("7", "9", 1, Some("ff"));
        strip_identity_headers(&mut headers);
        assert!(headers.get(USER_ID_HEADER).is_none());
        assert!(headers.get(SESSION_ID_HEADER).is_none());
        assert!(headers.get(IDENTITY_TIMESTAMP_HEADER).is_none());
        assert!(headers.get(IDENTITY_SIGNATURE_HEADER).is_none());
    }

}
