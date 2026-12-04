//! # 路由访问策略声明文件
//!
//! 访问策略、分组归属与免授权白名单不再由 `#[router]` 宏收集、也不由服务启动
//! 自报，而是写成每个服务一份的 YAML 声明文件，由 adm 导入并生成网关快照。
//!
//! ## 为什么保留编译期路由清单
//!
//! 声明文件需要与「代码里真实注册的路由」比对，才能发现漏声明、多声明。
//! 因此宏仍然只生成**方法 + 服务内路径模板**这一最小事实（[`RouteSpec`]），
//! 不再生成名称/主体/操作类型/分组等权限元数据——后者全部以声明文件为准。
//!
//! ## 文件格式
//!
//! ```yaml
//! service: jobx-svr
//! version: 1
//! defaultAccessPolicy: inherit
//! routes:
//!   - method: GET
//!     path: /jobx/job/list
//!     accessPolicy: authz
//!     group: 平台管理/外部服务路由/任务计划
//! authnWhitelist:
//!   - method: GET
//!     path: /jobx/overview/summary
//!     reason: 首页统计，登录即可
//!     source: auto
//! ```
//!
//! 规范见仓库文档 `doc/路由访问策略声明.md`。

use crate::web::RouteSpec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};

/// 路由级访问策略。一条路由一个值；`inherit` 由网关实例默认兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessPolicy {
    /// 未声明，随实例默认
    #[default]
    Inherit,
    /// 不要求令牌，剥离客户端身份头，不判权
    Public,
    /// 必须认证，只要求登录，不查权限点
    Authn,
    /// 必须认证，并按全局 authz-mode 检查权限点
    Authz,
    /// 直接拒绝，不转发
    Deny,
    /// 机器身份通道；服务身份未实现前直接拒绝
    Api,
}

impl AccessPolicy {
    /// 是否要求有效令牌（`public` 之外都要求，`inherit` 由调用方先解析）
    pub fn requires_authentication(self) -> bool {
        matches!(self, AccessPolicy::Authn | AccessPolicy::Authz | AccessPolicy::Api)
    }

    /// 是否要查权限点
    pub fn requires_authorization(self) -> bool {
        matches!(self, AccessPolicy::Authz)
    }
}

/// 免授权白名单来源
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhitelistSource {
    /// 由声明文件/规则推导出的过渡条目
    Auto,
    /// 人工确认维护
    #[default]
    Manual,
}

impl WhitelistSource {
    pub fn as_str(self) -> &'static str {
        match self {
            WhitelistSource::Auto => "auto",
            WhitelistSource::Manual => "manual",
        }
    }
}

/// 一份服务路由访问策略声明
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutePolicyFile {
    /// 服务编码，例如 `jobx-svr`
    pub service: String,
    /// 文件格式版本，当前只接受 1
    #[serde(default = "default_version")]
    pub version: u32,
    /// 服务级默认策略；单条路由未写 `accessPolicy` 时使用
    #[serde(default)]
    pub default_access_policy: AccessPolicy,
    /// 真实注册路由的完整声明
    pub routes: Vec<RoutePolicyEntry>,
    /// 免授权白名单（命中后仍必须认证）
    #[serde(default)]
    pub authn_whitelist: Vec<AuthnWhitelistRule>,
}

fn default_version() -> u32 {
    1
}

/// 一条路由的访问策略声明
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutePolicyEntry {
    /// HTTP 方法（大小写不敏感，校验后统一大写）
    pub method: String,
    /// 服务内路径模板，例如 `/jobx/job/{id}`
    pub path: String,
    /// 访问策略；不写随服务默认
    #[serde(default)]
    pub access_policy: AccessPolicy,
    /// 权限分组（主体路径）。`authz` 路由新建权限点时必填；
    /// 已有 URN 映射时可以不写，导入器会复用原权限点。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 说明（给维护者看的理由）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 免授权白名单条目：方法 + URL 精确匹配，禁止前缀通配
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthnWhitelistRule {
    /// HTTP 方法
    pub method: String,
    /// 精确 URL（不含参数与通配符）
    pub path: String,
    /// 为什么可以免授权（必填）
    pub reason: String,
    /// 来源：auto / manual
    #[serde(default)]
    pub source: WhitelistSource,
    /// 是否启用；停用后导入不得自动复活
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// 校验结果：错误会阻断导入；差异与冲突用于报告。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyValidation {
    /// 阻断性错误（格式、重复、非法字段）
    pub errors: Vec<String>,
    /// 代码里有、声明文件里没有的路由
    pub code_only: Vec<RouteKey>,
    /// 声明文件里有、代码里没有注册的路由
    pub file_only: Vec<RouteKey>,
    /// 白名单与路由策略冲突（`authz` 降级 / `public` 冗余 / `deny`·`api` 禁止）
    pub conflicts: Vec<String>,
}

impl PolicyValidation {
    /// 是否可以导入：无错误，且没有声明了但代码不存在的路由。
    ///
    /// 「代码里有但没声明」按 `deny` 处理（不进快照，网关默认拒绝），
    /// 不阻断导入，但会在结果里列出，CI 应当把它当失败。
    pub fn importable(&self) -> bool {
        self.errors.is_empty() && self.file_only.is_empty()
    }
}

/// 路由键：`METHOD /path`
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteKey {
    pub method: String,
    pub path: String,
}

impl RouteKey {
    pub fn new(method: &str, path: &str) -> Self {
        Self {
            method: method.trim().to_ascii_uppercase(),
            path: path.trim().to_string(),
        }
    }
}

/// # 解析并校验声明文件
///
/// `specs` 是当前编译单元真实注册的路由。返回的 [`PolicyValidation`] 区分：
/// 格式错误、代码缺失声明、声明缺失代码、白名单与策略冲突。
pub fn validate(file: &RoutePolicyFile, specs: &[RouteSpec]) -> PolicyValidation {
    let mut result = PolicyValidation::default();

    if file.service.trim().is_empty() {
        result.errors.push("service 不能为空".to_string());
    }
    if file.version != 1 {
        result
            .errors
            .push(format!("不支持的声明文件版本 {}，当前只接受 1", file.version));
    }

    let mut declared = BTreeSet::new();
    for route in &file.routes {
        let key = RouteKey::new(&route.method, &route.path);
        if let Err(error) = validate_route_key(&key) {
            result.errors.push(error);
            continue;
        }
        if !declared.insert(key.clone()) {
            result
                .errors
                .push(format!("路由重复声明：{} {}", key.method, key.path));
        }
        let policy = effective_policy(file, route);
        if policy == AccessPolicy::Authz && route.group.as_deref().unwrap_or("").trim().is_empty() {
            result.errors.push(format!(
                "{} {} 声明为 authz 但没有 group；新建权限点必须给出分组",
                key.method, key.path
            ));
        }
    }

    let spec_keys: BTreeSet<RouteKey> = specs
        .iter()
        .map(|spec| RouteKey::new(spec.method, spec.template))
        .collect();
    // 空清单表示「本侧没有该服务的代码事实」——adm 导入外部服务声明文件时就是
    // 这种情况。此时不做双向差异比对，代码漂移由服务自己的 CI/启动校验负责。
    if !spec_keys.is_empty() {
        result.code_only = spec_keys.difference(&declared).cloned().collect();
        result.file_only = declared.difference(&spec_keys).cloned().collect();
    }

    let policies: HashMap<(String, String), AccessPolicy> = file
        .routes
        .iter()
        .map(|route| {
            (
                (
                    route.method.trim().to_ascii_uppercase(),
                    route.path.trim().to_string(),
                ),
                effective_policy(file, route),
            )
        })
        .collect();

    let mut whitelist_seen = BTreeSet::new();
    for rule in &file.authn_whitelist {
        let key = RouteKey::new(&rule.method, &rule.path);
        if let Err(error) = validate_whitelist_key(&key) {
            result.errors.push(error);
            continue;
        }
        if rule.reason.trim().is_empty() {
            result.errors.push(format!(
                "白名单 {} {} 缺少 reason；免授权条目必须写明理由",
                key.method, key.path
            ));
        }
        if !whitelist_seen.insert(key.clone()) {
            result
                .errors
                .push(format!("白名单重复：{} {}", key.method, key.path));
        }
        if let Some(policy) = policies.get(&(key.method.clone(), key.path.clone())) {
            match policy {
                AccessPolicy::Authz => result.conflicts.push(format!(
                    "降级告警：{} {} 声明 authz，却被白名单放进免授权；\
                     免授权仍要求登录，只跳过权限点判定",
                    key.method, key.path
                )),
                AccessPolicy::Public => result.conflicts.push(format!(
                    "冗余告警：{} {} 已经声明 public，白名单条目应删除",
                    key.method, key.path
                )),
                AccessPolicy::Deny | AccessPolicy::Api => result.errors.push(format!(
                    "禁止：{} {} 声明 {:?}，不得用免授权白名单绕过",
                    key.method, key.path, policy
                )),
                AccessPolicy::Authn | AccessPolicy::Inherit => {}
            }
        }
    }

    result
}

/// 解析 YAML 并校验
pub fn parse_and_validate(yaml: &str, specs: &[RouteSpec]) -> Result<(RoutePolicyFile, PolicyValidation), String> {
    let file: RoutePolicyFile =
        serde_yaml::from_str(yaml).map_err(|error| format!("声明文件解析失败: {error}"))?;
    let validation = validate(&file, specs);
    Ok((file, validation))
}

/// 路由最终生效的访问策略：单条优先，否则服务默认。
pub fn effective_policy(file: &RoutePolicyFile, route: &RoutePolicyEntry) -> AccessPolicy {
    if route.access_policy == AccessPolicy::Inherit {
        file.default_access_policy
    } else {
        route.access_policy
    }
}

fn validate_route_key(key: &RouteKey) -> Result<(), String> {
    if key.method.is_empty()
        || key.method.len() > 10
        || !key.method.chars().all(|c| c.is_ascii_alphabetic())
    {
        return Err(format!("非法 HTTP 方法: {:?}", key.method));
    }
    if !key.path.starts_with('/') || key.path.chars().count() > 200 {
        return Err(format!(
            "路径必须以 / 开头且不超过 200 字符: {:?}",
            key.path
        ));
    }
    if key.path.contains('?') || key.path.contains('#') {
        return Err(format!("路径不能带 query/fragment: {:?}", key.path));
    }
    if key.path.split('/').any(|segment| segment == "{}") {
        return Err(format!("路径参数段不能为空: {:?}", key.path));
    }
    Ok(())
}

fn validate_whitelist_key(key: &RouteKey) -> Result<(), String> {
    validate_route_key(key)?;
    if key.path.contains('*') || key.path.contains('{') || key.path.contains('}') {
        return Err(format!(
            "白名单只允许精确 URL，禁止前缀/参数通配: {} {}",
            key.method, key.path
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(method: &'static str, template: &'static str) -> RouteSpec {
        RouteSpec { method, template }
    }

    fn file(yaml: &str) -> RoutePolicyFile {
        serde_yaml::from_str(yaml).expect("YAML 应可解析")
    }

    #[test]
    fn 五档策略可解析且默认_inherit() {
        let parsed = file(
            r#"service: jobx-svr
routes:
  - method: GET
    path: /a
    accessPolicy: public
  - method: GET
    path: /b
    accessPolicy: authn
  - method: GET
    path: /c
    accessPolicy: authz
    group: 平台管理/外部服务路由/任务计划
  - method: GET
    path: /d
    accessPolicy: deny
  - method: GET
    path: /e
    accessPolicy: api
  - method: GET
    path: /f
"#,
        );
        assert_eq!(parsed.routes[0].access_policy, AccessPolicy::Public);
        assert_eq!(parsed.routes[1].access_policy, AccessPolicy::Authn);
        assert_eq!(parsed.routes[2].access_policy, AccessPolicy::Authz);
        assert_eq!(parsed.routes[3].access_policy, AccessPolicy::Deny);
        assert_eq!(parsed.routes[4].access_policy, AccessPolicy::Api);
        assert_eq!(parsed.routes[5].access_policy, AccessPolicy::Inherit);
    }

    #[test]
    fn 校验报出三类差异() {
        let parsed = file(
            r#"service: jobx-svr
routes:
  - method: GET
    path: /a
    accessPolicy: authz
    group: 平台管理/外部服务路由/任务计划
  - method: GET
    path: /gone
    accessPolicy: public
"#,
        );
        let validation = validate(&parsed, &[spec("GET", "/a"), spec("POST", "/b")]);
        assert_eq!(
            validation.code_only,
            vec![RouteKey::new("POST", "/b")],
            "代码里有但没声明"
        );
        assert_eq!(
            validation.file_only,
            vec![RouteKey::new("GET", "/gone")],
            "声明了但代码里没有"
        );
    }

    #[test]
    fn 空清单表示本侧没有代码事实不阻断外部服务导入() {
        let parsed = file(
            r#"service: jobx-svr
routes:
  - method: GET
    path: /jobx/job/list
    accessPolicy: authz
    group: 平台管理/外部服务路由/任务计划
"#,
        );
        let validation = validate(&parsed, &[]);
        assert!(
            validation.file_only.is_empty() && validation.code_only.is_empty(),
            "adm 侧没有 jobx 的代码清单时不应把整份声明判成多余"
        );
        assert!(validation.importable());
    }

    #[test]
    fn 白名单只允许精确_url() {
        let parsed = file(
            r#"service: jobx-svr
routes: []
authnWhitelist:
  - method: GET
    path: /a/*
    reason: 不允许前缀
"#,
        );
        let validation = validate(&parsed, &[]);
        assert!(
            validation.errors.iter().any(|error| error.contains("精确 URL")),
            "{:?}",
            validation.errors
        );
    }

    #[test]
    fn 白名单与_authz_冲突只告警_与_deny_冲突报错() {
        let parsed = file(
            r#"service: jobx-svr
routes:
  - method: GET
    path: /a
    accessPolicy: authz
    group: 平台管理/外部服务路由/任务计划
  - method: GET
    path: /b
    accessPolicy: deny
authnWhitelist:
  - method: GET
    path: /a
    reason: 过渡
  - method: GET
    path: /b
    reason: 绕过
"#,
        );
        let validation = validate(&parsed, &[spec("GET", "/a"), spec("GET", "/b")]);
        assert!(
            validation.conflicts.iter().any(|item| item.contains("降级告警")),
            "{:?}",
            validation.conflicts
        );
        assert!(
            validation.errors.iter().any(|error| error.contains("禁止")),
            "{:?}",
            validation.errors
        );
    }
}
