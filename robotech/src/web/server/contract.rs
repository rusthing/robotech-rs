//! # 接口契约视图（ContractDoc）
//!
//! 把进程内两份既有事实合成**一份可被机器读取的契约文档**，并对外只暴露三个只读端点：
//!
//! * `GET /_meta/contract`：服务级 OpenAPI 3.1 文档 + 每个操作的 `x-robotech` 扩展；
//! * `GET /_meta/contract/{module}`：按模块切片的同一份文档（只带被引用到的 schema）；
//! * `GET /_meta/health`：契约覆盖率摘要（路由总数 / 强类型数 / 占位数 / 未登记数）。
//!
//! ## 为什么不是"再写一套接口定义"
//!
//! 两半事实本来就在编译期生成好了：
//!
//! 1. [`ROUTE_SPEC_SLICE`](super::ROUTE_SPEC_SLICE)：`#[router]` 宏与 `.route(...)` 同源产出的
//!    `(方法, 服务内路径模板)`，就是真实路由表；
//! 2. [`API_DOC_SLICE`](super::API_DOC_SLICE)：`#[api_doc]` 聚合的 `#[utoipa::path]`，
//!    带请求体 / 参数 / 响应 schema。
//!
//! 这里做的只有三件事：**合并**成一份文档、用路由表补齐没有强类型注解的操作、
//! 在操作上写 `x-robotech{module, shape, source}` 供上层目录 join。不再有第四份人工清单。
//!
//! ## 覆盖率的含义
//!
//! * `source = typed`：操作来自 `#[utoipa::path]`，请求/响应 schema 是强类型的；
//! * `source = route`：操作只有路由事实，响应按统一 `Ro` 信封兜底占位——**这类是要补的欠账**；
//! * `unregistered`：文档里有、路由表里没有的操作。恒应为空，出现即说明注解漂移。
//!
//! ## 路径与 landed 位置
//!
//! 三个出口都是**产品面**，都合并于业务中间件（`ROUTER_LAYER_SLICE`）之后，
//! 与健康检查同档：服务侧不判身份、不拦，判权只在网关。
//!
//! * `/{service}/openapi.json` 与 `authn` 模式的 Swagger UI：**外部工具**从网关进来，
//!   `authn` 的含义是「网关要求登录」，由 gatex 按权限快照里的 URN 策略（`accessPolicy=authn`）
//!   判定；服务侧无条件信任，不再检查一次身份（两处判权会让同一份声明出现两种行为）。
//! * `/_meta/contract`、`/_meta/health`：**服务间机器读取**入口，只在 overlay 内网、
//!   不占外部入站端口，调用方（目录聚合、探活）不带身份头。
//!
//! 服务侧只读端口、不判身份——信任边界在网络层。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::Path as AxumPath;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;
use serde_json::json;
use tracing::{info, warn};
use utoipa::openapi::path::{HttpMethod, Operation, PathItem, Paths};
use utoipa::openapi::{Components, Info, OpenApi, Response as ApiResponse};
use utoipa_swagger_ui::{Config as SwaggerConfig, SwaggerUi, Url};

use crate::env::get_app_name;

use super::web_server_utils::{API_DOC_SLICE, collect_route_specs};

/// 契约文档根路径（服务级）
pub const CONTRACT_PATH: &str = "/_meta/contract";
/// 契约覆盖率摘要路径
pub const CONTRACT_HEALTH_PATH: &str = "/_meta/health";
/// 契约文档结构版本：`x-robotech.contractVersion`
pub const CONTRACT_SCHEMA_VERSION: u32 = 1;
/// 机器读取的公开文档路径后缀（`/{service}/openapi.json`）
pub const OPENAPI_SUFFIX: &str = "openapi.json";

/// 占位操作的统一响应说明
const DESC_OK: &str = "成功；统一 Ro 响应信封";
const DESC_BAD_REQUEST: &str = "参数或数据校验失败";
const DESC_UNAUTHORIZED: &str = "缺少或无效的身份";
const DESC_FORBIDDEN: &str = "功能或数据权限不足";
const DESC_INTERNAL: &str = "服务内部错误";

/// # 路径形状
///
/// 把参数段掩成 `{}`、通配段保留 `*`，与服务端权限投影（`perm-sync` 的 `route_shape`）
/// 使用同一套算法，因此契约里的 `shape` 可以直接和 `adm_route_registry.route_shape` join。
///
/// ## 参数
/// * `template` - 服务内路径模板，例如 `/adm/user/{id}`
///
/// ## 返回值
/// 掩码后的形状，例如 `/adm/user/{}`
pub fn route_shape(template: &str) -> String {
    template
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') && segment.ends_with('}') {
                if segment.starts_with("{*") { "*" } else { "{}" }
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// # 框架自带的路由（契约层 + 机器文档）
///
/// 这些路由由 `setup_web_server` 合并，不出现在任何 `ROUTER_SLICE` 里，
/// 因此 `collect_route_specs()` 看不到它们。契约文档在 `x-robotech.frameworkRoutes`
/// 里自述它们，上层目录据此不把它们误判成漂移。
///
/// 返回 `(方法, 路径模板)`；`swagger-ui` 的两条也在其中——它们是**平台契约面**的固定
/// 事实（[`swagger_ui_specs`]），与某个部署开不开 UI 无关：`authn` 模式下拍它、目录里
/// 也要认得它，才不至于把「登录可见的文档页」当成幽灵路由。是否真的挂上，看
/// `web.openapi-ui`，那是部署选择。
///
/// **可以写进声明文件的只有 [`gateway_route_specs`] 与 [`swagger_ui_specs`]**（见其说明）。
pub fn framework_route_specs(service: &str) -> Vec<(&'static str, String)> {
    let mut specs = vec![
        ("GET", CONTRACT_PATH.to_string()),
        ("GET", format!("{CONTRACT_PATH}/{{module}}")),
        ("GET", CONTRACT_HEALTH_PATH.to_string()),
        ("GET", format!("/{service}/{OPENAPI_SUFFIX}")),
    ];
    specs.extend(swagger_ui_specs(service));
    specs
}

/// # Swagger UI 的两条路由（`authn` 模式下才挂）
///
/// `web.openapi-ui = authn` 时，UI 从根路径搬到 `/{service}/swagger-ui`：
/// 根路径没有服务前缀，网关按前缀路由根本打不进来，人只能在服务器上开回环地址看。
/// 搬进前缀之后它是**一张要登录的页面**，就与其它路由同规则——`enforce` 下未登记
/// 一样 403，所以这两条必须被声明、也必须被网关授权索引认识。
///
/// 返回里带一条通配（`{*rest}`）：Swagger 的 CSS/JS 都是子路径，静态资源不是接口，
/// 但鉴权是按 URN 段匹配的，不声明通配就没有一条能过。
pub fn swagger_ui_specs(service: &str) -> Vec<(&'static str, String)> {
    vec![
        ("GET", format!("/{service}/swagger-ui")),
        ("GET", format!("/{service}/swagger-ui/{{*rest}}")),
    ]
}

/// # 是否为 Swagger UI 的路由
///
/// 契约文档的 `paths` 只放业务接口：把 UI 的 HTML/静态资源当成"操作"会让接口数、
/// schema 覆盖率两个数字都失真（它们不是接口，也没有 schema）。UI 由
/// `x-robotech.frameworkRoutes` 自述，目录据此不把登记表里的行误判成 `stale`。
pub fn is_swagger_ui_route(template: &str) -> bool {
    template.split('/').any(|segment| segment == "swagger-ui")
}

/// # 框架路由里可以进 `data/route.jsonl` 的那几条
///
/// `/_meta/*` 没有服务前缀。13 个服务都声明 `GET:/_meta/health`，网关的授权索引
/// 是按 URN 建的 `HashMap`（`compile_routes`），13 条会塌成 1 条、另外 12 条只能
/// 记成重复。所以它们只做**进程内**端点（健康检查、直连排障），不过网关、不声明。
///
/// `/{service}/openapi.json` 带服务前缀，能按前缀路由到具体服务，所以它既要声明、
/// 也确实是对外契约出口。
///
/// Swagger UI 的路由事实见 [`swagger_ui_specs`]：它是**平台契约面**的固定两条，
/// 声明文件一律包含它们，与某个部署开不开 `openapi-ui` 无关（挂不挂是部署选择，
/// 声明是平台口径）。
pub fn gateway_route_specs(service: &str) -> Vec<(&'static str, String)> {
    vec![("GET", format!("/{service}/{OPENAPI_SUFFIX}"))]
}

/// # 声明 Swagger UI 的路由事实
///
/// 由 `setup_web_server` 在 `authn` 模式下调用：它让 UI 的路由**事实**进到本进程的
/// 契约视图里（`/openapi.json` 的 paths 与覆盖率能看见它）。`local` / `off` 不声明：
/// 前者只开回环地址、网关卡在入口，后者根本不挂。
///
/// 门禁**不再**依赖它：声明文件里的两条 UI URN 是平台口径（[`swagger_ui_specs`]），
/// 与部署模式无关，见 [`check_route_declarations`]。
pub fn declare_swagger_routes(service: &str, mode: crate::web::OpenApiUiMode) {
    use crate::web::OpenApiUiMode;
    if mode != OpenApiUiMode::Authn {
        return;
    }
    for (method, template) in swagger_ui_specs(service) {
        super::declare_route(method, &template);
    }
}

/// # 路由声明的对账结论
///
/// 「代码」= `collect_route_specs()` 得到的业务路由 ∪ [`gateway_route_specs`]；
/// 「声明」= 各仓 `data/route.jsonl`（`perm-sync` 与网关授权的事实来源）。
#[derive(Debug, Default, Clone)]
pub struct RouteDeclarationReport {
    /// 代码侧条数
    pub expected: usize,
    /// 声明条数
    pub declared: usize,
    /// 代码有、声明无（上线后网关判「路径未登记」）
    pub missing: Vec<String>,
    /// 声明有、代码无（权限树里挂着永远打不到的接口）
    pub extra: Vec<String>,
}

impl RouteDeclarationReport {
    /// 双向相等才算通过
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty()
    }
}

/// # 对账：代码 vs `data/route.jsonl`
///
/// 不读文件（调用方传文本），解析失败按错误返回而不静默跳过——一行坏 JSON
/// 会让整份声明少一条，而少的那条正是「上线就 401」的那种。
///
/// 「代码侧期望」= 业务路由 ∪ [`gateway_route_specs`] ∪ [`swagger_ui_specs`]。
/// 契约面两条（`openapi.json`、`swagger-ui`）与部署配置无关地计入期望，因此本函数
/// **不读任何配置**：配置归 KV，测试读不到 KV，早前按仓里 toml 推断 `openapi-ui`
/// 的写法在配置迁进 KV 之后就必然误判（读到缺省 `local`，把两条声明判成多出来的）。
pub fn check_route_declarations(
    service: &str,
    declared_jsonl: &str,
) -> Result<RouteDeclarationReport, String> {
    let mut expected = collect_route_specs()
        .into_iter()
        .map(|spec| (spec.method.to_ascii_uppercase(), route_shape(spec.template)))
        .collect::<BTreeSet<_>>();
    for (method, template) in gateway_route_specs(service) {
        expected.insert((method.to_ascii_uppercase(), route_shape(&template)));
    }
    for (method, template) in swagger_ui_specs(service) {
        expected.insert((method.to_ascii_uppercase(), route_shape(&template)));
    }

    let mut declared = BTreeSet::new();
    for (index, line) in declared_jsonl.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("route.jsonl:{} 不是合法 JSON：{error}", index + 1))?;
        let method = value
            .get("m")
            .and_then(|item| item.as_str())
            .ok_or_else(|| format!("route.jsonl:{} 缺少 m", index + 1))?;
        let template = value
            .get("p")
            .and_then(|item| item.as_str())
            .ok_or_else(|| format!("route.jsonl:{} 缺少 p", index + 1))?;
        declared.insert((method.to_ascii_uppercase(), route_shape(template)));
    }

    let missing = expected
        .difference(&declared)
        .map(|(method, shape)| format!("{method} {shape}"))
        .collect::<Vec<_>>();
    let extra = declared
        .difference(&expected)
        .map(|(method, shape)| format!("{method} {shape}"))
        .collect::<Vec<_>>();

    Ok(RouteDeclarationReport {
        expected: expected.len(),
        declared: declared.len(),
        missing,
        extra,
    })
}

/// # 断言对账通过（供各仓一个测试调用）
///
/// 失败时的输出要能直接照着改，所以分「缺声明」「幽灵声明」两段列，并对
/// `/_meta/*` 这种框架端点给出专门提示——它的错法是把 13 个服务塌成一条。
pub fn assert_route_declarations(service: &str, declared_jsonl: &str) {
    let report = match check_route_declarations(service, declared_jsonl) {
        Ok(report) => report,
        Err(error) => panic!("{service} 路由声明读不了：{error}"),
    };
    if report.is_ok() {
        return;
    }

    let mut message = format!(
        "{service} 路由声明与代码注册不一致（代码 {} 条 / 声明 {} 条）：",
        report.expected, report.declared
    );
    if !report.missing.is_empty() {
        message.push_str(&format!(
            "\n\n【代码有、data/route.jsonl 未声明】{} 条，上线后网关判「路径未登记」：",
            report.missing.len()
        ));
        for item in report.missing.iter().take(40) {
            message.push_str(&format!("\n  {item}"));
        }
        message.push_str("\n  补声明后按 `m`/`p`/`a` 三字段加行（授权类再加 `g`/`o`）。");
    }
    if !report.extra.is_empty() {
        message.push_str(&format!(
            "\n\n【声明有、代码里没有】{} 条，权限树里挂着永远打不到的接口：",
            report.extra.len()
        ));
        for item in report.extra.iter().take(40) {
            message.push_str(&format!("\n  {item}"));
        }
        if report.extra.iter().any(|item| item.contains(" /_meta/")) {
            message.push_str(
                "\n  注意：`/_meta/*` 是进程内端点，网关授权索引按 URN 建表，多个服务各声明一次会塌成一条。\n  只声明 `/{服务}/openapi.json`（见 gateway_route_specs）。",
            );
        }
    }
    panic!("{message}");
}

/// 取路径的第一段作为服务键（`/adm/user/{id}` → `adm`）
fn service_of(template: &str) -> Option<&str> {
    template
        .split('/')
        .nth(1)
        .filter(|segment| !segment.is_empty())
}

/// 取路径的第二段作为模块键（`/adm/user/{id}` → `user`），缺省归入 `root`
fn module_of(template: &str) -> &str {
    template
        .split('/')
        .nth(2)
        .filter(|segment| !segment.is_empty())
        .unwrap_or("root")
}

/// # 本进程的对外服务键（对外路径前缀）
///
/// 与 [`ContractDoc::service`] 同源：都取真实路由表里出现次数最多的前缀，
/// 因此“契约里写的服务键”和“路由挂在哪个前缀下”只有一个来源。
///
/// **不要用 `get_app_name()` 顶替**：那是**部署单元名**（`uiam-svr`），比服务键多一段
/// `-svr`。网关按 `/{svc}-svr/**` 路由并在转发前剥掉这层前缀，进程里再以
/// `/{app_name}/swagger-ui` 挂 UI，到达时已经被剥成 `/swagger-ui`——图上写着“登录可见”，
/// 实际谁都打不开（2026-12-21 线上实测 13 个服务全部 404）。
pub fn contract_service() -> String {
    let specs = collect_route_specs();
    dominant_service(specs.iter().map(|spec| spec.template))
}

/// 取路由表里出现次数最多的服务键，作为本进程的对外前缀
fn dominant_service(templates: impl Iterator<Item = &'static str>) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for template in templates {
        if let Some(service) = service_of(template) {
            *counts.entry(service).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(service, _)| service.to_string())
        .unwrap_or_else(|| get_app_name())
}

/// 方法字符串转 utoipa 的 [`HttpMethod`]，不认识的方法返回 `None`
fn http_method(method: &str) -> Option<HttpMethod> {
    match method.to_ascii_uppercase().as_str() {
        "GET" => Some(HttpMethod::Get),
        "POST" => Some(HttpMethod::Post),
        "PUT" => Some(HttpMethod::Put),
        "DELETE" => Some(HttpMethod::Delete),
        "PATCH" => Some(HttpMethod::Patch),
        "OPTIONS" => Some(HttpMethod::Options),
        "HEAD" => Some(HttpMethod::Head),
        "TRACE" => Some(HttpMethod::Trace),
        _ => None,
    }
}

/// 取出 [`PathItem`] 上指定方法对应的操作
fn operation_mut<'a>(item: &'a mut PathItem, method: &str) -> Option<&'a mut Operation> {
    match method.to_ascii_uppercase().as_str() {
        "GET" => item.get.as_mut(),
        "PUT" => item.put.as_mut(),
        "POST" => item.post.as_mut(),
        "DELETE" => item.delete.as_mut(),
        "PATCH" => item.patch.as_mut(),
        "OPTIONS" => item.options.as_mut(),
        "HEAD" => item.head.as_mut(),
        "TRACE" => item.trace.as_mut(),
        _ => None,
    }
}

/// 列出 [`PathItem`] 上已声明的方法
fn methods_of(item: &PathItem) -> Vec<&'static str> {
    [
        ("GET", item.get.is_some()),
        ("PUT", item.put.is_some()),
        ("POST", item.post.is_some()),
        ("DELETE", item.delete.is_some()),
        ("PATCH", item.patch.is_some()),
        ("OPTIONS", item.options.is_some()),
        ("HEAD", item.head.is_some()),
        ("TRACE", item.trace.is_some()),
    ]
    .into_iter()
    .filter_map(|(method, present)| present.then_some(method))
    .collect()
}

/// 契约覆盖率摘要
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractHealth {
    /// 服务键（对外路径前缀）
    pub service: String,
    /// 契约文档结构版本
    pub contract_version: u32,
    /// 模块数
    pub modules: usize,
    /// 真实路由总数
    pub routes_total: usize,
    /// 带强类型注解的操作数
    pub routes_typed: usize,
    /// 只有路由事实、按统一信封占位的操作数
    pub routes_placeholder: usize,
    /// 文档里有、路由表里没有的操作数（恒应为 0）
    pub routes_unregistered: usize,
    /// 强类型覆盖率（0~1，保留 4 位）
    pub coverage: f64,
    /// 文档生成时间（毫秒时间戳）
    pub generated_at_ms: u64,
}

/// # 进程级契约文档
///
/// 启动时构建一次、序列化一次，之后所有请求只读。构建开销落在启动阶段而不是请求路径上。
pub struct ContractDoc {
    /// 服务键（对外路径前缀）
    service: String,
    /// 模块名集合（排序后）
    modules: BTreeSet<String>,
    /// 未登记的 `METHOD 路径`（文档有、路由表无）
    unregistered: Vec<String>,
    /// 覆盖率摘要
    health: ContractHealth,
    /// 合并后的文档（按模块切片时以它为基底）
    openapi: OpenApi,
    /// 预序列化的服务级文档
    json: String,
}

impl ContractDoc {
    /// 服务键
    pub fn service(&self) -> &str {
        &self.service
    }

    /// 覆盖率摘要
    pub fn health(&self) -> &ContractHealth {
        &self.health
    }

    /// 预序列化的服务级文档
    pub fn json(&self) -> &str {
        &self.json
    }

    /// 机器读取的公开文档路径：`/{service}/openapi.json`
    pub fn openapi_path(&self) -> String {
        format!("/{}/{}", self.service, OPENAPI_SUFFIX)
    }

    /// 按模块切片的文档；模块不存在返回 `None`
    pub fn module_json(&self, module: &str) -> Option<String> {
        self.module_openapi(module)?.to_json().ok()
    }

    /// 按模块切出完整文档：只保留该模块的路径，并把 schema 收窄到被引用到的闭包
    fn module_openapi(&self, module: &str) -> Option<OpenApi> {
        let mut paths = Paths::new();
        for (path, item) in &self.openapi.paths.paths {
            if module_of(path) == module {
                paths.paths.insert(path.clone(), item.clone());
            }
        }
        if paths.paths.is_empty() {
            return None;
        }

        let mut doc = self.openapi.clone();
        doc.paths = paths;

        let mut referenced = BTreeSet::new();
        if let Ok(value) = serde_json::to_value(&doc.paths) {
            collect_schema_refs(&value, &mut referenced);
        }

        let mut components = Components::new();
        if let Some(source) = &self.openapi.components {
            // 非 schema 的组件体量小且常被路径引用，整体带上；schema 按引用闭包收窄。
            components.responses = source.responses.clone();
            components.parameters = source.parameters.clone();
            components.request_bodies = source.request_bodies.clone();
            components.security_schemes = source.security_schemes.clone();

            let mut schemas = BTreeMap::new();
            let mut queue = referenced.into_iter().collect::<Vec<_>>();
            while let Some(name) = queue.pop() {
                if schemas.contains_key(&name) {
                    continue;
                }
                let Some(schema) = source.schemas.get(&name) else {
                    continue;
                };
                if let Ok(value) = serde_json::to_value(schema) {
                    let mut nested = BTreeSet::new();
                    collect_schema_refs(&value, &mut nested);
                    queue.extend(nested);
                }
                schemas.insert(name, schema.clone());
            }
            components.schemas = schemas;
        }
        doc.components = Some(components);
        Some(doc)
    }
}

/// 递归收集 `#/components/schemas/{name}` 引用
fn collect_schema_refs(value: &serde_json::Value, out: &mut BTreeSet<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(reference)) = map.get("$ref")
                && let Some(name) = reference.strip_prefix("#/components/schemas/")
            {
                out.insert(name.to_string());
            }
            for nested in map.values() {
                collect_schema_refs(nested, out);
            }
        }
        serde_json::Value::Array(items) => {
            for nested in items {
                collect_schema_refs(nested, out);
            }
        }
        _ => {}
    }
}

/// 合并 [`Components`]，返回 schema 名冲突次数（后到的保留先到的）
fn merge_components(dst: &mut Components, src: Components) -> usize {
    let mut collisions = 0;
    for (name, schema) in src.schemas {
        if dst.schemas.insert(name, schema).is_some() {
            collisions += 1;
        }
    }
    dst.responses.extend(src.responses);
    dst.parameters.extend(src.parameters);
    dst.request_bodies.extend(src.request_bodies);
    dst.examples.extend(src.examples);
    dst.headers.extend(src.headers);
    dst.security_schemes.extend(src.security_schemes);
    dst.callbacks.extend(src.callbacks);
    collisions
}

/// 归一化路由事实：按模板 + 方法排序并去重
fn normalized_specs() -> Vec<super::web_server_utils::RouteSpec> {
    let mut specs = collect_route_specs();
    // Swagger UI 的路由是运行期声明进来的（`authn` 模式），它不是接口：
    // 放进 `paths` 会让接口数、schema 覆盖率两个数字都失真。它在
    // `x-robotech.frameworkRoutes` 里自述，目录据此对齐登记表。
    specs.retain(|spec| !is_swagger_ui_route(spec.template));
    specs.sort_by(|left, right| {
        left.template
            .cmp(right.template)
            .then_with(|| left.method.cmp(right.method))
    });
    specs.dedup();
    specs
}

/// 在没有强类型注解时补齐操作：统一信封 + 通用错误码
fn placeholder_operation(module: &str, operation_id: &str) -> Operation {
    Operation::builder()
        .tag(module)
        .operation_id(Some(operation_id))
        .response("200", ApiResponse::new(DESC_OK))
        .response("400", ApiResponse::new(DESC_BAD_REQUEST))
        .response("401", ApiResponse::new(DESC_UNAUTHORIZED))
        .response("403", ApiResponse::new(DESC_FORBIDDEN))
        .response("500", ApiResponse::new(DESC_INTERNAL))
        .build()
}

/// 给操作写入 `operationId` 与 `x-robotech` 扩展
///
/// `#[ctrl]` 生成的 `operationId` 只是处理器名（`get_by_query_dto`），每个 CRUD 模块都有，
/// **跨模块重复**，不能当跨服务定位符用。这里统一改写为 `{METHOD}:{shape}`（与网关 URN
/// 同族），原处理器名降级保留到 `x-robotech.handler`，前端仍可展示。
fn annotate_operation(
    operation: &mut Operation,
    operation_id: &str,
    module: &str,
    shape: &str,
    source: &str,
) {
    let handler = operation.operation_id.take();
    operation.operation_id = Some(operation_id.to_string());
    if operation.tags.as_ref().is_none_or(Vec::is_empty) {
        operation.tags = Some(vec![module.to_string()]);
    }
    let mut extension = json!({
        "module": module,
        "shape": shape,
        "source": source,
    });
    if let Some(handler) = handler.filter(|handler| handler != operation_id) {
        extension["handler"] = json!(handler);
    }
    operation
        .extensions
        .get_or_insert_with(Default::default)
        .insert("x-robotech".to_string(), extension);
}

impl ContractDoc {
    /// 构建契约文档
    fn build() -> Self {
        let specs = normalized_specs();
        let service = dominant_service(specs.iter().map(|spec| spec.template));
        let mut doc = OpenApi::new(
            Info::new(
                format!("{service} 接口契约"),
                format!("contract.{CONTRACT_SCHEMA_VERSION}"),
            ),
            Paths::new(),
        );

        // 1) 合并各模块的强类型文档
        let mut components = Components::new();
        let mut schema_collisions = 0usize;
        for build_api_doc in API_DOC_SLICE.iter() {
            let api = build_api_doc();
            doc.paths.merge(api.paths);
            if let Some(module_components) = api.components {
                schema_collisions += merge_components(&mut components, module_components);
            }
        }
        if schema_collisions > 0 {
            warn!(
                collisions = schema_collisions,
                "契约文档合并时出现同名 schema，已保留先注册的定义；建议按 {{module}}.{{Type}} 命名"
            );
        }
        doc.components = Some(components);

        // 2) 用真实路由表补齐 / 标注
        let mut typed = 0usize;
        let mut placeholder = 0usize;
        let mut modules = BTreeSet::new();
        let mut uncovered = Vec::new();
        for spec in &specs {
            let method = spec.method.to_ascii_uppercase();
            let shape = route_shape(spec.template);
            let module = module_of(spec.template);
            modules.insert(module.to_string());
            let operation_id = format!("{method}:{shape}");

            match doc
                .paths
                .paths
                .get_mut(spec.template)
                .and_then(|item| operation_mut(item, &method))
            {
                Some(operation) => {
                    annotate_operation(operation, &operation_id, module, &shape, "typed");
                    typed += 1;
                }
                None => uncovered.push(spec),
            }
        }
        for spec in uncovered {
            let method = spec.method.to_ascii_uppercase();
            let shape = route_shape(spec.template);
            let module = module_of(spec.template);
            let operation_id = format!("{method}:{shape}");
            let Some(http_method) = http_method(&method) else {
                continue;
            };
            doc.paths.add_path_operation(
                spec.template,
                vec![http_method],
                placeholder_operation(module, &operation_id),
            );
            if let Some(item) = doc.paths.paths.get_mut(spec.template) {
                if let Some(operation) = operation_mut(item, &method) {
                    annotate_operation(operation, &operation_id, module, &shape, "route");
                }
            }
            placeholder += 1;
        }

        // 3) 反查漂移：文档里有、路由表里没有
        let registered = specs
            .iter()
            .map(|spec| (spec.method.to_ascii_uppercase(), spec.template.to_string()))
            .collect::<BTreeSet<_>>();
        let mut unregistered = Vec::new();
        for (path, item) in &doc.paths.paths {
            for method in methods_of(item) {
                if !registered.contains(&(method.to_string(), path.clone())) {
                    unregistered.push(format!("{method} {path}"));
                }
            }
        }
        unregistered.sort();
        if !unregistered.is_empty() {
            warn!(
                count = unregistered.len(),
                "契约文档存在未登记操作（文档有、路由表无）：{:?}",
                unregistered.iter().take(5).collect::<Vec<_>>()
            );
        }

        let generated_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default();
        let coverage = if specs.is_empty() {
            0.0
        } else {
            ((typed as f64 / specs.len() as f64) * 10_000.0).round() / 10_000.0
        };

        // 框架注入的端点（`/_meta/*`、`/{service}/openapi.json`）不进 `paths`：
        // 它们不是业务接口，塞进去会污染模块统计。但必须自述，否则上层目录
        // 无法区分「登记表里有、代码里没有」的真实漂移与这些框架端点。
        let framework_routes = framework_route_specs(&service)
            .into_iter()
            .map(|(method, template)| {
                json!({
                    "method": method,
                    "template": template,
                    "shape": route_shape(&template),
                })
            })
            .collect::<Vec<_>>();

        doc.extensions.get_or_insert_with(Default::default).insert(
            "x-robotech".to_string(),
            json!({
                "contractVersion": CONTRACT_SCHEMA_VERSION,
                "service": service,
                "generatedAtMs": generated_at_ms,
                "modules": modules.len(),
                "routes": {
                    "total": specs.len(),
                    "typed": typed,
                    "placeholder": placeholder,
                },
                "frameworkRoutes": framework_routes,
                "unregistered": unregistered,
            }),
        );

        let json = match doc.to_json() {
            Ok(json) => json,
            Err(error) => {
                warn!(%error, "契约文档序列化失败，降级为空文档");
                "{}".to_string()
            }
        };

        let health = ContractHealth {
            service: service.clone(),
            contract_version: CONTRACT_SCHEMA_VERSION,
            modules: modules.len(),
            routes_total: specs.len(),
            routes_typed: typed,
            routes_placeholder: placeholder,
            routes_unregistered: unregistered.len(),
            coverage,
            generated_at_ms,
        };

        Self {
            service,
            modules,
            unregistered,
            health,
            openapi: doc,
            json,
        }
    }

    /// 模块名集合
    pub fn modules(&self) -> impl Iterator<Item = &str> {
        self.modules.iter().map(String::as_str)
    }

    /// 未登记操作列表
    pub fn unregistered(&self) -> &[String] {
        &self.unregistered
    }
}

/// 进程级契约文档；首次访问时构建
static CONTRACT: LazyLock<ContractDoc> = LazyLock::new(ContractDoc::build);

/// 取进程级契约文档
pub fn contract_doc() -> &'static ContractDoc {
    &CONTRACT
}

/// # 启动期初始化契约文档
///
/// 在 `setup_web_server` 合并路由前调用：构建一次并打出覆盖率日志，
/// 避免把构建开销压到第一个请求上。
///
/// ## 返回值
/// 进程级契约文档的静态引用
pub fn init_contract_doc() -> &'static ContractDoc {
    let doc = contract_doc();
    let health = doc.health();
    info!(
        service = %health.service,
        modules = health.modules,
        routes = health.routes_total,
        typed = health.routes_typed,
        placeholder = health.routes_placeholder,
        unregistered = health.routes_unregistered,
        coverage = health.coverage,
        "接口契约视图就绪"
    );
    doc
}

/// 返回预序列化的 JSON
fn json_text(body: &str) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body.to_string(),
    )
        .into_response()
}

/// `GET /_meta/contract`
async fn contract_handler() -> Response {
    json_text(contract_doc().json())
}

/// `GET /_meta/health`
async fn contract_health_handler() -> Response {
    match serde_json::to_string(contract_doc().health()) {
        Ok(body) => json_text(&body),
        Err(error) => {
            warn!(%error, "契约摘要序列化失败");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// `GET /_meta/contract/{module}`
async fn contract_module_handler(AxumPath(module): AxumPath<String>) -> Response {
    match contract_doc().module_json(&module) {
        Some(body) => json_text(&body),
        None => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            json!({ "error": "module_not_found", "module": module }).to_string(),
        )
            .into_response(),
    }
}

/// # 契约端点路由
///
/// 三个只读端点，需要在业务中间件**之前**合并，从而落在业务鉴权覆盖范围内。
pub fn contract_router() -> Router {
    Router::new()
        .route(CONTRACT_HEALTH_PATH, get(contract_health_handler))
        .route(CONTRACT_PATH, get(contract_handler))
        .route(
            &format!("{CONTRACT_PATH}/{{module}}"),
            get(contract_module_handler),
        )
}

/// # 机器读取的公开文档路由
///
/// `GET /{service}/openapi.json`，与 `/_meta/contract` 同一份字节，供第三方工具与
/// 目录读模型拉取。同样在业务中间件之前合并。
pub fn openapi_router() -> Router {
    Router::new().route(&contract_doc().openapi_path(), get(contract_handler))
}

/// # 文档视图（Swagger UI）
///
/// 只挂一份服务级文档，不再暴露按模块切分的 194 个 URL。
/// 返回的 Router 由调用方决定挂不挂策略（`local` 模式自己包一层仅本地访问）。
///
/// `path` 由调用方给：`local` 模式挂根路径（只给回环、不进网关路径空间），
/// `authn` 模式挂 `/{service}/swagger-ui`（进网关、要走身份）。Swagger UI 的
/// `index.html` 全部用相对路径引资源，所以搬到子路径下 CSS/JS 照样能取到。
pub fn swagger_router(path: &str) -> Router {
    let config = SwaggerConfig::new([Url::from(contract_doc().openapi_path())]);
    SwaggerUi::new(path.to_string()).config(config).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::RouteSpec;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use linkme::distributed_slice;
    use tower::ServiceExt;
    use utoipa::OpenApi as _;

    // ---- 测试用的假服务：一条强类型路由 + 一条只有路由事实的路由 ----
    //
    // 注册进真实的 distributed_slice，验证「合并 → 补齐 → 覆盖率」整条链路，
    // 而不是只测纯函数。

    #[utoipa::path(get, path = "/demo/user/page", responses((status = 200, body = String)))]
    async fn demo_page() {}

    #[derive(utoipa::OpenApi)]
    #[openapi(paths(demo_page))]
    struct DemoApiDoc;

    #[distributed_slice(API_DOC_SLICE)]
    static DEMO_API_DOC: fn() -> OpenApi = DemoApiDoc::openapi;

    const DEMO_SPECS: &[RouteSpec] = &[
        RouteSpec {
            method: "GET",
            template: "/demo/user/page",
        },
        RouteSpec {
            method: "POST",
            template: "/demo/user/save",
        },
    ];

    #[distributed_slice(super::super::web_server_utils::ROUTE_SPEC_SLICE)]
    static DEMO_SPEC: fn() -> &'static [RouteSpec] = || DEMO_SPECS;

    #[test]
    fn shape_masks_parameters_and_keeps_wildcards() {
        assert_eq!(route_shape("/adm/user/{id}"), "/adm/user/{}");
        assert_eq!(route_shape("/adm/user/{*rest}"), "/adm/user/*");
        assert_eq!(route_shape("/adm/user/page"), "/adm/user/page");
    }

    #[test]
    fn swagger_ui_specs_are_prefixed_and_masked() {
        // 只有带服务前缀才能被网关按前缀转发；通配段给静态资源用，网关按 URN 段匹配。
        let specs = swagger_ui_specs("adm");
        let shapes = specs
            .iter()
            .map(|(method, template)| (method.to_string(), route_shape(template)))
            .collect::<Vec<_>>();
        assert_eq!(
            shapes,
            vec![
                ("GET".to_string(), "/adm/swagger-ui".to_string()),
                ("GET".to_string(), "/adm/swagger-ui/*".to_string()),
            ]
        );
        assert!(is_swagger_ui_route("/adm/swagger-ui"));
        assert!(is_swagger_ui_route("/adm/swagger-ui/{*rest}"));
        assert!(!is_swagger_ui_route("/adm/user/{id}"));
    }

    #[test]
    fn gateway_specs_keep_only_the_prefixed_one() {
        // 只有带服务前缀的那条能按前缀路由到具体服务；`/_meta/*` 13 个服务各声明
        // 一次会在网关按 URN 建的索引里塌成一条。
        let specs = gateway_route_specs("adm");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].1, "/adm/openapi.json");
        // 4 条框架端点 + 2 条 Swagger UI（后者只在 `authn` 模式声明，见
        // `declare_swagger_routes`；这里只测"自述清单"包含它们）
        assert_eq!(framework_route_specs("adm").len(), 6);
    }

    #[test]
    fn declaration_report_matches_both_directions() {
        // demo 的代码路由是 2 条业务 + 1 条框架（`/demo/openapi.json`）
        let ok = check_route_declarations(
            "demo",
            r#"{"m":"GET","p":"/demo/user/page"}
{"m":"POST","p":"/demo/user/save"}
{"m":"GET","p":"/demo/openapi.json","a":"authn"}"#,
        )
        .expect("解析");
        assert_eq!(ok.expected, 3);
        assert_eq!(ok.declared, 3);
        assert!(ok.is_ok(), "{ok:?}");

        let missing = check_route_declarations(
            "demo",
            r#"{"m":"GET","p":"/demo/user/page"}
{"m":"GET","p":"/demo/openapi.json"}"#,
        )
        .expect("解析");
        assert_eq!(missing.missing, vec!["POST /demo/user/save".to_string()]);

        // 各服务都声明 `/_meta/health` 是最典型的错法
        let extra = check_route_declarations(
            "demo",
            r#"{"m":"GET","p":"/demo/user/page"}
{"m":"POST","p":"/demo/user/save"}
{"m":"GET","p":"/demo/openapi.json"}
{"m":"GET","p":"/_meta/health"}"#,
        )
        .expect("解析");
        assert_eq!(extra.extra, vec!["GET /_meta/health".to_string()]);
    }

    #[test]
    fn module_and_service_come_from_path_segments() {
        assert_eq!(service_of("/adm/user/{id}"), Some("adm"));
        assert_eq!(module_of("/adm/user/{id}"), "user");
        assert_eq!(module_of("/adm"), "root");
        assert_eq!(service_of("/"), None);
    }

    #[test]
    fn dominant_service_is_the_most_frequent_prefix() {
        let templates = ["/adm/user", "/adm/role", "/other/x"].into_iter();
        assert_eq!(dominant_service(templates), "adm");
    }

    /// Swagger UI 的挂载路径与声明路径必须来自同一个服务键。
    ///
    /// 线上教训（2026-12-21）：挂载用过 `get_app_name()`（`uiam-svr`）、声明用的是
    /// 服务键（`uiam`），网关把 `/{svc}-svr` 前缀剥掉后进程里只剩 `/swagger-ui`，
    /// 13 个服务的人读 UI 全部 404，而契约自述里却写着“登录可见”。
    #[test]
    fn swagger_ui_paths_follow_the_service_key() {
        let specs = swagger_ui_specs("uiam");
        assert_eq!(
            specs,
            vec![
                ("GET", "/uiam/swagger-ui".to_string()),
                ("GET", "/uiam/swagger-ui/{*rest}".to_string()),
            ]
        );
        // 声明进契约 `frameworkRoutes` 的也是同一份路径
        let declared: Vec<String> = framework_route_specs("uiam")
            .into_iter()
            .map(|(_, template)| template)
            .collect();
        assert!(declared.contains(&"/uiam/swagger-ui".to_string()));
        assert!(declared.contains(&"/uiam/openapi.json".to_string()));
    }

    #[test]
    fn schema_refs_are_collected_transitively() {
        let value = json!({
            "a": { "$ref": "#/components/schemas/Ro«UserVo»" },
            "b": [ { "items": { "$ref": "#/components/schemas/PageRx«Ro«UserVo»»" } } ]
        });
        let mut refs = BTreeSet::new();
        collect_schema_refs(&value, &mut refs);
        assert_eq!(refs.len(), 2);
        assert!(refs.contains("Ro«UserVo»"));
    }

    #[test]
    fn contract_doc_merges_typed_and_route_facts() {
        let doc = ContractDoc::build();
        let health = doc.health();
        assert_eq!(health.service, "demo");
        assert_eq!(health.routes_total, 2, "路由事实总数");
        assert_eq!(health.routes_typed, 1, "page 有强类型注解");
        assert_eq!(health.routes_placeholder, 1, "save 需要占位补齐");
        assert_eq!(health.routes_unregistered, 0);
        assert_eq!(health.coverage, 0.5);

        let value: serde_json::Value = serde_json::from_str(doc.json()).expect("契约 JSON");
        assert_eq!(value["openapi"], "3.1.0");
        assert_eq!(
            value["x-robotech"]["contractVersion"],
            CONTRACT_SCHEMA_VERSION
        );
        assert_eq!(
            value["paths"]["/demo/user/page"]["get"]["x-robotech"]["source"],
            "typed"
        );
        assert_eq!(
            value["paths"]["/demo/user/save"]["post"]["x-robotech"]["source"],
            "route"
        );
        assert_eq!(
            value["paths"]["/demo/user/save"]["post"]["operationId"],
            "POST:/demo/user/save"
        );
        assert_eq!(
            value["paths"]["/demo/user/page"]["get"]["tags"][0], "user",
            "缺 tag 的操作按模块补"
        );
        // 框架自述端点：不进 paths（不污染模块统计），但要能被上层读到，
        // 否则登记表里的这几条会被误判成漂移。
        let framework = value["x-robotech"]["frameworkRoutes"]
            .as_array()
            .expect("应自述框架端点");
        assert_eq!(framework.len(), 6);
        let shapes = framework
            .iter()
            .map(|item| item["shape"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert!(shapes.contains(&"/_meta/contract"));
        assert!(shapes.contains(&"/_meta/contract/{}"));
        assert!(shapes.contains(&"/_meta/health"));
        assert!(shapes.contains(&"/demo/openapi.json"));
        assert!(shapes.contains(&"/demo/swagger-ui"));
        assert!(shapes.contains(&"/demo/swagger-ui/*"));
        assert!(value["paths"]["/_meta/health"].is_null(), "不进业务 paths");
    }

    #[test]
    fn module_slice_keeps_only_its_own_paths() {
        let doc = ContractDoc::build();
        let module: serde_json::Value =
            serde_json::from_str(&doc.module_json("user").expect("user 模块存在")).expect("JSON");
        assert!(module["paths"]["/demo/user/page"].is_object());
        assert!(doc.module_json("不存在的模块").is_none());
    }

    #[tokio::test]
    async fn endpoints_serve_contract_health_and_module() {
        let router = contract_router();
        for (uri, expected) in [
            (CONTRACT_PATH, 200u16),
            (CONTRACT_HEALTH_PATH, 200),
            ("/_meta/contract/user", 200),
            ("/_meta/contract/absent", 404),
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .expect("响应");
            assert_eq!(response.status().as_u16(), expected, "{uri}");
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(CONTRACT_HEALTH_PATH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("响应");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let health: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(health["routesTotal"], 2);
    }

    #[tokio::test]
    async fn machine_readable_doc_is_served_at_service_prefix() {
        let path = contract_doc().openapi_path();
        assert_eq!(path, "/demo/openapi.json");
        let response = openapi_router()
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .expect("响应");
        assert_eq!(response.status().as_u16(), 200);
    }
}
