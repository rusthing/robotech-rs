use crate::env::{get_app_name, set_app_instance_id};
use crate::log::redact_debug;
use crate::web::middleware::{
    ForbiddenUrnsState, IdentityMode, IpBanState, LocalOnlyUrnsState,
    forbidden_urns_middleware,
    identity_signature_middleware, init_identity_policy, ip_ban_middleware, local_only_middleware,
    local_only_urns_middleware,
};
use crate::web::{
    HttpsConfig, OpenApiUiMode, WEB_SERVER_CONFIG_KEY, WebServerConfig, WebServerError, build_cors,
    build_https, contract_router, declare_swagger_routes, init_contract_doc, openapi_router,
    swagger_router,
};
use axum::{Router, debug_handler, middleware, routing::get};
use config::Value;
use linkme::distributed_slice;
use robotech_macros::log_call;
use socket2::{Domain, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tower_http::trace::TraceLayer;
use tracing::{debug, error, info};
use utoipa::openapi::OpenApi;
use wheel_rs::config_utils::has_config_changed;
use wheel_rs::ipnet_utils::get_local_ip;
use wheel_rs::process::terminate_process;

/// # 路由注册切片
///
/// 通过 `#[distributed_slice]` 注册的路由构建函数集合，各业务模块在此注册路由，
/// `setup_web_server` 会合并这些路由。
#[distributed_slice]
pub static ROUTER_SLICE: [fn() -> Router];

/// # API 文档注册切片
///
/// 通过 `#[distributed_slice]` 注册的 API 文档（OpenApi）构建函数集合，用于聚合各模块的
/// `#[utoipa::path]` 片段。`setup_web_server` 会把它们合并成**一份服务级契约文档**，
/// 对外只提供 `/_meta/contract` 与 `/{service}/openapi.json`。
///
/// 这里没有"模块地址"这个概念：模块只存在于文档内部的 `x-robotech` 来源标注里，
/// 按路由形状推导。早期切片是 `fn() -> (Url, OpenApi)`，那个 `Url` 在服务级契约之后
/// 已成为死值——留着它等于允许有人再挂一个对外地址，所以直接拿掉。
#[distributed_slice]
pub static API_DOC_SLICE: [fn() -> OpenApi];

/// # 业务路由中间件注册切片
///
/// 业务模块通过 `#[distributed_slice(ROUTER_LAYER_SLICE)]` 注册
/// `fn(Router) -> Router`，`setup_web_server` 在合并完 [`ROUTER_SLICE`] 里所有
/// 业务路由之后、注册健康检查与 Swagger 之前，按切片遍历顺序依次执行
/// `router = apply(router)`，等价于对全部业务路由统一 `.layer(...)` / `.route_layer(...)`。
///
/// ## 用法
///
/// ```ignore
/// use axum::{middleware, Router};
/// use linkme::distributed_slice;
/// use robotech::web::ROUTER_LAYER_SLICE;
///
/// #[distributed_slice(ROUTER_LAYER_SLICE)]
/// static REQUIRE_IDENTITY_LAYER: fn(Router) -> Router = require_identity_layer;
///
/// fn require_identity_layer(router: Router) -> Router {
///     // 需要保留未匹配路径的 404 时用 route_layer
///     router.route_layer(middleware::from_fn(require_identity))
/// }
/// ```
///
/// ## 覆盖范围
///
/// 只覆盖 [`ROUTER_SLICE`] 注册的业务路由（含业务模块里的 `nest` 子路由），
/// **不覆盖**健康检查与 Swagger UI：健康检查是启动自检与探针的入口，不能被业务鉴权拦住。
///
/// 未匹配路径的行为取决于注册项用哪个方法：
/// * `Router::route_layer`：只包住已注册路由，未知路径仍是 404（推荐）；
/// * `Router::layer`：axum 会把被 layer 包装过的 fallback 一起合并进来，
///   未知路径也会进入中间件（例如返回 401 而不是 404）。需要保留 404 语义时不要用 `layer`。
///
/// ## 顺序
///
/// 后应用的位于外层（与连续调用 `Router::layer` / `route_layer` 一致）；
/// 切片元素的遍历顺序由链接顺序决定，跨 crate 不保证稳定，
/// 因此**多个注册项之间不要有先后依赖**，需要固定顺序时合并成一个注册项。
///
/// ## 空切片
///
/// 没有注册项时循环零次，Router 与未引入该扩展点时完全一致，无额外分配或包装。
#[distributed_slice]
pub static ROUTER_LAYER_SLICE: [fn(Router) -> Router];

/// # 一条已注册路由的编译期事实
///
/// **只包含方法 + 服务内路径模板**，用于「声明文件 ↔ 真实路由表」校验。
/// 权限名称、主体、操作类型、分组归属、访问策略全部来自声明文件，不再由宏生成；
/// 宏这里只回答一个机器能核对的问题：这个服务到底注册了哪些 `(方法, 路径)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSpec {
    /// HTTP 方法（大写）
    pub method: &'static str,
    /// 服务内路径模板，例如 `/jobx/job/{id}`
    pub template: &'static str,
}

/// `#[router]` 宏在生成 `.route(...)` 的同时，把同一份路由事实注册到这里。
///
/// 清单与真实注册必须来自同一处，否则校验器会拿一份和路由不一致的伪造清单。
/// 模板是**服务内路径**（`/jobx/group/{id}`），不带网关的 `/{svc}` 前缀；
/// `{id}` 这类参数段保留原样。
#[distributed_slice]
pub static ROUTE_SPEC_SLICE: [fn() -> &'static [RouteSpec]];

/// # 运行期声明的路由事实
///
/// `#[router]` 的清单是编译期静态的；但有些路由**只能运行期才有**——路径来自配置
/// （`msg.ws.path`）、或者处理器需要构造期参数，只能手写一棵 `Router` 塞进
/// [`ROUTER_SLICE`]。这类路由如果不额外声明，就会从契约文档、覆盖率、权限声明校验
/// 里整条消失：网关按前缀照常转发，权限表里却没有它，`enforce` 一开就是 401。
///
/// 所以手写路由必须调 [`declare_route`] 把同一份事实说一遍。`ROUTER_SLICE` 的构建
/// 发生在 `init_contract_doc()` 之前，声明能赶上契约视图的第一次构建。
static RUNTIME_ROUTES: std::sync::LazyLock<std::sync::Mutex<Vec<RouteSpec>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// # 声明一条运行期路由
///
/// `#[router]` 之外手写 `Router` 时，为每条路由调用一次，`template` 用服务内路径
/// （`/msg/ws`），与宏产出的形状一致：`{id}` 这类参数段保留原样。
///
/// 幂等：同一 `(方法, 路径)` 重复声明只会记一条——配置热更新会重建 `Router`，
/// 重建时重复调用不该让路由表翻倍。字符串会泄漏到进程结束（数量有上限：等于手写
/// 路由条数），这是把配置值变成 `'static` 的唯一办法。
pub fn declare_route(method: &str, template: &str) {
    let spec = RouteSpec {
        method: Box::leak(method.to_ascii_uppercase().into_boxed_str()),
        template: Box::leak(template.to_string().into_boxed_str()),
    };
    match RUNTIME_ROUTES.lock() {
        Ok(mut routes) => {
            if !routes.contains(&spec) {
                routes.push(spec);
            }
        }
        Err(error) => {
            let mut routes = error.into_inner();
            if !routes.contains(&spec) {
                routes.push(spec);
            }
        }
    }
}

/// # 收集进程内全部已注册路由事实
///
/// 顺序由链接顺序决定（运行期声明排在静态清单之后），调用方需要稳定顺序时自行排序。
/// 同一 `(方法, 路径)` 只保留首次出现——宏与 [`declare_route`] 都声明了同一条时，
/// 契约视图不该把它算两次。
pub fn collect_route_specs() -> Vec<RouteSpec> {
    let runtime = RUNTIME_ROUTES
        .lock()
        .map(|routes| routes.clone())
        .unwrap_or_else(|error| error.into_inner().clone());
    merge_specs(
        ROUTE_SPEC_SLICE
            .iter()
            .flat_map(|entry| entry().iter().copied()),
        runtime,
    )
}

/// # 合并静态清单与运行期声明
///
/// 纯函数：`(方法, 路径)` 首次出现为准，后者只补漏。抽出来是为了让「去重与合并」
/// 能被单独验证——运行期声明是进程级全局状态，在测试里往里塞路由会和同进程其他
/// 测试的「本服务恰好 N 条」断言互相污染，只能测纯逻辑。
fn merge_specs(
    static_specs: impl IntoIterator<Item = RouteSpec>,
    runtime: Vec<RouteSpec>,
) -> Vec<RouteSpec> {
    let mut specs = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for spec in static_specs.into_iter().chain(runtime) {
        if seen.insert((spec.method, spec.template)) {
            specs.push(spec);
        }
    }
    specs
}

/// # 依次应用业务路由中间件
///
/// 抽成函数便于单测覆盖“空切片”和“后应用者在外层”两条语义。
///
/// ## 参数
/// * `router` - 已合并完业务路由的 Router
/// * `layers` - 中间件应用函数，按迭代顺序执行
///
/// ## 返回值
/// 应用完所有中间件后的 Router
fn apply_router_layers(
    mut router: Router,
    layers: impl IntoIterator<Item = fn(Router) -> Router>,
) -> Router {
    for apply_layer in layers {
        router = apply_layer(router);
    }
    router
}

use arc_swap::ArcSwapOption;
use std::sync::atomic::{AtomicU16, Ordering};

static WEB_SERVICE_HANDLES: ArcSwapOption<Vec<JoinHandle<()>>> = ArcSwapOption::const_empty();
static STOP_WEB_SERVICE_SENDER: ArcSwapOption<broadcast::Sender<()>> = ArcSwapOption::const_empty();
static WEB_LISTEN_PORT: AtomicU16 = AtomicU16::new(0);
static HEALTH_CHECK_URI: ArcSwapOption<String> = ArcSwapOption::const_empty();
static HEALTH_CHECK_URL_HTTP_PROTOCOL: ArcSwapOption<String> = ArcSwapOption::const_empty();

/// # 获取 Web 服务器实际监听端口
///
/// ## 返回值
/// 返回服务器当前实际监听的端口；若服务器尚未启动（端口为 0），返回 `None`。
pub fn get_web_listen_port() -> Option<u16> {
    let port = WEB_LISTEN_PORT.load(Ordering::Relaxed);
    if port == 0 { None } else { Some(port) }
}

/// # 获取健康检查 URI
///
/// ## 返回值
/// 返回当前配置的健康检查路径；未配置时默认返回 `/actuator/health`。
pub fn get_health_check_uri() -> String {
    HEALTH_CHECK_URI
        .load()
        .as_ref()
        .map(|u| (**u).clone())
        .unwrap_or_else(|| "/actuator/health".to_string())
}

/// # 获取健康检查 URL 使用的 HTTP 协议
///
/// ## 返回值
/// 返回当前 Web 服务使用的协议（`http` 或 `https`）；服务尚未启动时返回 `None`。
pub fn get_health_check_url_http_protocol() -> Option<String> {
    HEALTH_CHECK_URL_HTTP_PROTOCOL
        .load()
        .as_ref()
        .map(|u| (**u).clone())
}

fn set_web_service_handles(value: Vec<JoinHandle<()>>) {
    WEB_SERVICE_HANDLES.store(Some(Arc::new(value)));
}

fn take_web_service_handles() -> Option<Vec<JoinHandle<()>>> {
    let arc_opt = WEB_SERVICE_HANDLES.swap(None);
    match arc_opt {
        Some(arc) => match Arc::try_unwrap(arc) {
            Ok(v) => Some(v),
            Err(arc) => {
                error!("WEB_SERVICE_HANDLES still referenced elsewhere, aborting them instead");
                for h in arc.iter() {
                    h.abort();
                }
                None
            }
        },
        None => None,
    }
}

fn set_stop_web_service_sender(value: broadcast::Sender<()>) {
    STOP_WEB_SERVICE_SENDER.store(Some(Arc::new(value)));
}

fn take_stop_web_service_sender() -> Option<broadcast::Sender<()>> {
    let arc_opt = STOP_WEB_SERVICE_SENDER.swap(None);
    arc_opt.map(|arc| (*arc).clone())
}

/// # 健康检查端点
///
/// 提供简单的健康检查接口，返回 `"Ok"` 表示服务正常运行。
///
/// ## 返回值
/// 恒返回字符串字面量 `"Ok"`。
#[debug_handler]
#[log_call]
pub async fn health() -> &'static str {
    "Ok"
}

/// # 初始化并启动 Web 服务器
///
/// 根据配置构建路由、挂载健康检查与 Swagger 文档，添加日志/IP 拦截/禁止访问/
/// 仅本地访问/CORS 等中间件，绑定监听地址并启动服务；支持端口复用与无缝重启。
///
/// ## 参数
/// * `web_server_config` - Web 服务器配置
/// * `port_of_args` - 命令行参数指定的端口（优先于配置文件中的端口）
/// * `old_pid` - 旧应用进程的 PID（用于无缝重启时停止旧应用）
/// * `changed` - 配置变更集合，用于判断 Web 配置是否发生变化
///
/// ## 返回值
/// * `Ok(())` - 启动成功（或配置未变化无需重启）
/// * `Err(WebServerError)` - 配置解析、监听绑定或启动失败
#[log_call]
pub async fn setup_web_server(
    web_server_config: WebServerConfig,
    port_of_args: Option<u16>,
    old_pid: Option<u32>,
    changed: &Option<HashMap<String, Value>>,
) -> Result<(), WebServerError> {
    // 配置里带 identity 密钥，打日志前先脱敏
    info!("setup web server...: {}", redact_debug(&format!("{web_server_config:?}")));
    if changed
        .as_ref()
        .map(|changed| has_config_changed(WEB_SERVER_CONFIG_KEY, changed))
        .unwrap_or(true)
    {
        let WebServerConfig {
            bind: binds,
            port: port_option,
            listen: listens,
            mut reuse_port,
            https: https_config,
            forbidden_urns,
            local_only_urns,
            ip_white_list,
            ip_black_list,
            log_enabled,
            cors: cors_config,
            health_check,
            openapi_ui,
            identity,
            start_wait_timeout,
            start_retry_interval,
            terminate_old_app_wait_timeout,
            terminate_old_app_retry_interval,
        } = web_server_config;
        let health_check_uri = &health_check.uri;
        HEALTH_CHECK_URI.store(Some(Arc::new(health_check_uri.clone())));

        let (is_random_port, listen_binds) =
            get_listen_binds(port_of_args, binds, port_option, listens)?;
        if listen_binds.is_empty() {
            Err(WebServerError::ParseListenBinds(
                "没有配置监听绑定".to_string(),
            ))?;
        }

        let mut old_web_service_handles = take_web_service_handles();
        let stop_old_web_service_sender = take_stop_web_service_sender();

        if is_random_port {
            // 如果是随机端口，则不会开启复用端口(无意义)
            reuse_port = false;
        } else if !reuse_port {
            // 如果不是随机端口，且不是复用端口，则先停止旧服务或应用，然后才能启动新的服务
            if let Some(old_pid) = old_pid {
                // 停止旧应用
                terminate_old_app(
                    old_pid,
                    terminate_old_app_wait_timeout,
                    terminate_old_app_retry_interval,
                )
                .await?;
            } else {
                // 停止旧服务
                if let Some(web_service_handles) = old_web_service_handles.take() {
                    stop_old_web_service(stop_old_web_service_sender.clone(), web_service_handles)
                        .await?;
                }
            }
        }

        // 初始化路由
        let mut router = Router::new();
        for build_router in ROUTER_SLICE.iter() {
            router = router.merge(build_router());
        }
        // Swagger UI 的路由事实先声明，再建契约视图：`authn` 模式下它是一条要过网关
        // 鉴权的路由，契约、门禁、权限声明三处必须都看得见它。
        //
        // 前缀必须取服务键（`uiam`），不能取应用名（`uiam-svr`）：网关按 `/{svc}-svr/**`
        // 路由并剥前缀，用应用名挂 UI 等于挂在 `/swagger-ui`，网关卡在入口、进程里也
        // 只剩裸路径，两头都 404。
        let service = super::contract::contract_service();
        declare_swagger_routes(&service, openapi_ui);
        // 契约视图先构建一次：覆盖率日志落在启动阶段，而不是第一个请求上。
        init_contract_doc();
        // 人读的 Swagger UI 路由器（是否真的挂上，取决于 `openapi-ui` 模式与合并位置）：
        // `authn` 模式与契约面同档（见下面 `apply_router_layers` 之后），`local` 模式自己
        // 包一层仅本地访问。挂载路径直接取声明用的那一份（`swagger_ui_specs`），
        // 声明与挂载因此不可能再各写一套而悄悄分叉。
        let swagger = match openapi_ui {
            OpenApiUiMode::Off => None,
            // 根路径：不进网关的路径空间，只给本机/跳板机开。
            OpenApiUiMode::Local => Some(swagger_router("/swagger-ui")),
            // 服务前缀下：网关按前缀转得进来，登录要求由网关判。
            OpenApiUiMode::Authn => super::contract::swagger_ui_specs(&service)
                .into_iter()
                .next()
                .map(|(_, path)| swagger_router(&path)),
        };
        // 业务可注册的全局路由中间件：**只**包住业务路由。
        //
        // 放在这里的四个原因：
        // 1. 健康检查是启动自检（wait_for_web_server_ready）和探针入口，请求不带业务头，
        //    被身份层包住会导致启动超时；
        // 2. 契约面（`/{service}/openapi.json`、`authn` 模式的 Swagger UI）是**产品面**，
        //    `authn` 的含义是「网关要求登录」，判权只发生在网关（gatex 按快照里的 URN 策略
        //    判定）。服务侧再检查一次身份就是第二处判权：有过四家服务各自加了身份中间件，
        //    结果同样是「登录可见」的契约端点，九家回 200、四家回 401，同一份声明两种行为；
        // 3. 内网读者（uiam 目录聚合、CI 门禁、接口速查）不带身份头读契约，也不该被拦；
        // 4. 位置在框架全局 layer（CORS / IP 拦截等）之内，预检请求不会走到这里。
        // 未匹配路径的 404 语义由注册项决定：用 route_layer 保持 404，用 layer 则会被一起包住。
        // 身份头签名校验：包在业务中间件**外侧**，要求下游看到的身份已经过证明。
        // 只包到这里为止的路由（仅业务路由），契约面与健康检查都在其后注册。
        init_identity_policy(&identity);
        if identity.mode != IdentityMode::Off {
            router = router.layer(middleware::from_fn(identity_signature_middleware));
        }
        router = apply_router_layers(router, ROUTER_LAYER_SLICE.iter().copied());
        // 契约面：外部工具的标准出口 `/{service}/openapi.json` + 人读的 Swagger UI。
        // 放在业务中间件之后合并，与 `/_meta/*`、健康检查同档：服务侧不判身份、不拦，
        // 信任边界在网络层（只有网关有外部入站端口），判权在网关。
        router = router.merge(openapi_router());
        if let (OpenApiUiMode::Authn, Some(swagger)) = (openapi_ui, swagger.as_ref()) {
            router = router.merge(swagger.clone());
        }
        // 服务间机器读取入口：`/_meta/contract`、`/_meta/health`。
        // 放在业务中间件之后合并，因此不带身份头的内网调用（目录聚合、探活）也能读到；
        // 与下面的 `health_check_uri` 同档。它们不在网关路由空间里，外部进不来。
        router = router.merge(contract_router());
        // 判断是否暴露健康检查
        if health_check.exposed {
            router = router.route(health_check_uri, get(health));
        } else {
            router = router.route(
                health_check_uri,
                get(health).layer(axum::middleware::from_fn(local_only_middleware)),
            );
        }
        // 仅本地模式的 Swagger UI：自己包一层仅本地访问，不依赖 IP 名单是否配了。
        if let (OpenApiUiMode::Local, Some(swagger)) = (openapi_ui, swagger) {
            router = router.merge(swagger.layer(middleware::from_fn(local_only_middleware)));
        }

        // 添加日志中间件
        if log_enabled {
            router = router.layer(TraceLayer::new_for_http());
        }
        // 添加IP拦截中间件
        if !ip_white_list.is_empty() || !ip_black_list.is_empty() {
            let ip_ban_state = IpBanState {
                ip_white_list: Arc::new(ip_white_list.clone()),
                ip_black_list: Arc::new(ip_black_list.clone()),
            };
            router = router.layer(middleware::from_fn_with_state(
                ip_ban_state.clone(),
                ip_ban_middleware,
            ));
        }
        // 添加禁止访问中间件
        if !forbidden_urns.is_empty() {
            let forbidden_urns_state = ForbiddenUrnsState {
                forbidden_urns: Arc::new(forbidden_urns.clone()),
            };
            router = router.layer(middleware::from_fn_with_state(
                forbidden_urns_state.clone(),
                forbidden_urns_middleware,
            ));
        }
        // 添加仅本地访问中间件
        if !local_only_urns.is_empty() {
            let local_only_urns_state = LocalOnlyUrnsState {
                local_only_urns: Arc::new(local_only_urns.clone()),
            };
            router = router.layer(middleware::from_fn_with_state(
                local_only_urns_state.clone(),
                local_only_urns_middleware,
            ));
        }
        // 添加CORS中间件
        if let Some(cors_layer) = build_cors(&cors_config)? {
            router = router.layer(cors_layer);
        }

        // 判断HTTP协议
        let http_protocol = if let Some(https_config) = https_config.clone()
            && https_config.enabled
        {
            "https"
        } else {
            "http"
        };

        // 绑定地址及端口，并启动服务
        let (stop_web_service_sender, stop_web_service_receiver) = broadcast::channel::<()>(1);
        let (health_check_url_prefix, web_service_handles) = bind_and_start(
            router,
            reuse_port,
            listen_binds,
            http_protocol,
            https_config,
            stop_web_service_receiver,
        )?;

        // 如果没有旧服务，则等待新服务器启动成功
        if old_web_service_handles.is_none() {
            let heath_check_url = format!("{health_check_url_prefix}{health_check_uri}");
            wait_for_web_server_ready(
                heath_check_url.as_str(),
                start_wait_timeout,
                start_retry_interval,
            )
            .await?;
        }

        // 如果是随机端口或复用端口，则可以在前面先启动新的服务，后面这里再停止旧的服务或应用
        if is_random_port || reuse_port {
            if let Some(old_pid) = old_pid {
                // 停止旧应用
                terminate_old_app(
                    old_pid,
                    terminate_old_app_wait_timeout,
                    terminate_old_app_retry_interval,
                )
                .await?;
            } else {
                // 停止旧服务
                if let Some(web_service_handles) = old_web_service_handles.take() {
                    tokio::spawn({
                        let stop_old_web_service_sender = stop_old_web_service_sender.clone();
                        async move {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            stop_old_web_service(stop_old_web_service_sender, web_service_handles)
                                .await
                        }
                    });
                }
            }
        }

        set_web_service_handles(web_service_handles);
        set_stop_web_service_sender(stop_web_service_sender);
        HEALTH_CHECK_URL_HTTP_PROTOCOL.store(Some(Arc::new(http_protocol.to_string())));
    }
    Ok(())
}

/// # 创建支持端口复用的TCP监听器
///
/// 创建一个支持SO_REUSEADDR和SO_REUSEPORT选项的TCP监听器，用于实现无缝重启
///
/// ## 参数
/// * `bind` - 要监听的 IP 地址字符串（IPv6 地址可带方括号，会被自动去除）
/// * `port` - 要监听的端口号
/// * `reuse_port` - 是否启用 SO_REUSEPORT 端口复用
///
/// ## 返回值
/// 返回配置好的TcpListener实例
///
/// ## 错误处理
/// * IP地址格式无效时会返回错误
/// * socket创建失败时会返回错误
/// * 设置socket选项失败时会返回错误
/// * 绑定地址失败时会返回错误
/// * 开始监听失败时会返回错误
#[log_call]
pub fn create_listener(
    mut bind: String,
    port: u16,
    reuse_port: bool,
) -> Result<TcpListener, WebServerError> {
    // 如果是IPv6地址，去除方括号
    if bind.starts_with('[') && bind.ends_with(']') {
        bind = bind[1..bind.len() - 1].to_string();
    }

    // 解析 IP 地址
    let ip_addr: IpAddr = bind
        .parse()
        .map_err(|_| WebServerError::Socket("无效的 IP 地址格式".to_string()))?;
    let addr: &SocketAddr = &SocketAddr::new(ip_addr, port);
    // 创建 socket
    let socket = Socket::new(
        Domain::for_address(*addr),
        Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .map_err(|e| WebServerError::Socket(format!("创建 socket 失败: {e}")))?;

    // 设置端口复用选项（关键）
    // SO_REUSEADDR: 允许绑定到处于 TIME_WAIT 状态的地址
    // SO_REUSEPORT: 允许多个进程/线程绑定到同一个端口
    socket
        .set_reuse_address(true)
        .map_err(|e| WebServerError::Socket(format!("设置地址复用选项失败: {e}")))?;
    socket
        .set_reuse_port(reuse_port)
        .map_err(|e| WebServerError::Socket(format!("设置端口复用选项失败: {e}")))?;

    // 设置非阻塞模式（actix-web 要求）
    socket
        .set_nonblocking(true)
        .map_err(|e| WebServerError::Socket(format!("设置非阻塞模式失败: {e}")))?;

    // 绑定地址
    socket
        .bind(&(*addr).into())
        .map_err(|e| WebServerError::Socket(format!("绑定{addr}失败: {e}")))?;

    // 开始监听（backlog 设置为 1024）
    socket
        .listen(1024)
        .map_err(|e| WebServerError::Socket(format!("开始监听{addr}失败: {e}",)))?;

    // 转换为标准库的 TcpListener
    Ok(TcpListener::from(socket))
}

/// # 等待Web服务器准备就绪
///
/// 通过健康检查端点轮询等待Web服务器完全启动并准备好接受请求
///
/// ## 参数
/// * `health_check_url` - 健康检查URL
/// * `wait_timeout` - 最大等待时间
/// * `retry_interval` - 重试间隔时间
///
/// ## 返回值
/// * `Ok(())` - 服务器准备就绪
/// * `Err(WebServerError::StartWebServerTimeout)` - 在 `wait_timeout` 内未通过健康检查
async fn wait_for_web_server_ready(
    health_check_url: &str,
    wait_timeout: Duration,
    retry_interval: Duration,
) -> Result<(), WebServerError> {
    let client = if health_check_url.starts_with("https://") {
        reqwest::Client::builder()
            .danger_accept_invalid_certs(true) // 忽略未认证的证书
            .timeout(retry_interval) // 单次请求超时，失败后继续重试
            .connect_timeout(retry_interval) // 连接超时，快速失败
            .build()
            .map_err(|e| WebServerError::BuildReqwestClient(e.to_string()))?
    } else {
        reqwest::Client::builder()
            .timeout(retry_interval) // 单次请求超时，失败后继续重试
            .connect_timeout(retry_interval) // 连接超时，快速失败
            .build()
            .map_err(|e| WebServerError::BuildReqwestClient(e.to_string()))?
    };
    timeout(wait_timeout, async move {
        Ok(loop {
            tokio::time::sleep(retry_interval).await;
            if let Ok(response) = client.get(health_check_url).send().await {
                if response.status().is_success() {
                    info!("Web服务器通过健康检查，启动完成.");
                    break;
                }
            }
        })
    })
    .await
    .map_err(|_| WebServerError::StartWebServerTimeout(health_check_url.to_string()))?
}

/// # 停止 Web 服务
///
/// 向当前运行中的 Web 服务发送停止信号，并等待所有服务任务结束。
///
/// ## 返回值
/// * `Ok(())` - 服务已停止
/// * `Err(WebServerError)` - 停止信号发送失败或服务任务等待失败
pub async fn stop_web_service() -> Result<(), WebServerError> {
    if let Some(stop_web_service_sender) = take_stop_web_service_sender() {
        stop_web_service_sender
            .send(())
            .map_err(|e| WebServerError::StopService(e.to_string()))?;
    }
    if let Some(web_service_handles) = take_web_service_handles() {
        for web_service_handle in web_service_handles {
            let _ = web_service_handle
                .await
                .map_err(|e| WebServerError::StopService(e.to_string()))?;
        }
    }
    Ok(())
}

/// # 停止旧的 Web 服务
///
/// 向旧服务的停止信号发送端发送信号，并等待旧服务任务结束，用于无缝重启场景。
///
/// ## 参数
/// * `old_sender` - 旧服务的停止信号发送端（可选）
/// * `old_handles` - 旧服务的任务句柄列表
///
/// ## 返回值
/// * `Ok(())` - 旧服务已停止
/// * `Err(WebServerError)` - 停止信号发送失败或任务等待失败
pub async fn stop_old_web_service(
    old_sender: Option<broadcast::Sender<()>>,
    old_handles: Vec<JoinHandle<()>>,
) -> Result<(), WebServerError> {
    if let Some(old_sender) = old_sender {
        old_sender
            .send(())
            .map_err(|e| WebServerError::StopService(e.to_string()))?;
    }
    for web_service_handle in old_handles {
        let _ = web_service_handle
            .await
            .map_err(|e| WebServerError::StopService(e.to_string()))?;
    }
    Ok(())
}

/// # 停止旧的 Web 服务器
///
/// 向指定 PID 的旧应用进程发送停止信号并等待其退出，用于无缝重启场景。
///
/// ## 参数
/// * `old_pid` - 旧应用进程 PID
/// * `wait_timeout` - 等待进程退出的超时时间
/// * `retry_interval` - 检查进程是否退出的重试间隔
///
/// ## 返回值
/// * `Ok(())` - 旧进程已停止
/// * `Err(WebServerError)` - 停止进程失败（底层错误为 `ProcessError`）
async fn terminate_old_app(
    old_pid: u32,
    wait_timeout: Duration,
    retry_interval: Duration,
) -> Result<(), WebServerError> {
    debug!("停止运行旧的Web服务器...");
    terminate_process(old_pid, wait_timeout, retry_interval).await?;
    Ok(())
}

fn get_listen_binds(
    port_of_args: Option<u16>,
    binds: Vec<String>,
    mut port_option: Option<u16>,
    listens: Vec<String>,
) -> Result<(bool, Vec<(String, u16)>), WebServerError> {
    // 如果命令行参数指定了端口，则使用命令行指定的端口
    if port_of_args.is_some() {
        port_option = port_of_args;
    }

    // 根据传入参数初步判断是否随机端口
    let mut is_random_port = true;
    let port = port_option.unwrap_or(0);
    if port != 0 {
        is_random_port = false;
    }

    // 创建监听绑定地址数组
    let mut listen_binds = vec![];
    // 解析绑定地址
    if !binds.is_empty() {
        for bind in binds {
            listen_binds.push((bind, port));
        }
    } else if listens.is_empty() {
        // 如果bind和listen都未配置，默认绑定 "0.0.0.0"
        listen_binds.push(("0.0.0.0".to_string(), port));
    }
    // 解析监听地址
    for listen in &listens {
        // 解析地址，支持 IPv4 和 IPv6（带方括号）格式
        // IPv6 格式如 "[::1]:8080"，需要先去除方括号再解析
        let (bind, port_str) = if listen.starts_with('[') {
            // IPv6 格式：[::1]:8080
            if let Some(bracket_end) = listen.find(']') {
                let bind = listen[1..bracket_end].to_string();
                let port_str = &listen[bracket_end + 2..]; // 跳过 "]:"
                (bind, port_str)
            } else {
                return Err(WebServerError::ParsePort(listen.to_string()));
            }
        } else {
            // IPv4 格式：127.0.0.1:8080 或仅端口 8080
            let parts: Vec<&str> = listen.rsplitn(2, ':').collect();
            if parts.len() == 2 {
                (parts[1].to_string(), parts[0])
            } else {
                ("0.0.0.0".to_string(), parts[0])
            }
        };

        let port: u16 = port_str
            .parse()
            .map_err(|_| WebServerError::ParsePort(listen.to_string()))?;
        if port != 0 {
            is_random_port = false;
        }
        listen_binds.push((bind, port));
    }
    Ok((is_random_port, listen_binds))
}

#[log_call]
fn bind_and_start(
    router: Router,
    reuse_port: bool,
    listen_binds: Vec<(String, u16)>,
    http_protocol: &str,
    https_config: Option<HttpsConfig>,
    stop_web_service_receiver: broadcast::Receiver<()>,
) -> Result<(String, Vec<JoinHandle<()>>), WebServerError> {
    let mut web_service_handles = Vec::new();
    let mut health_check_url_prefix = None;
    for (bind, port) in listen_binds {
        let tcp_listener = create_listener(bind.to_string(), port, reuse_port)?;
        // 在 serve 之前获取实际端口
        let actual_addr = tcp_listener.local_addr()?;
        WEB_LISTEN_PORT.store(actual_addr.port(), Ordering::Relaxed);

        // 获取端口后立即更新全局实例 ID
        if let Ok(ip) = get_local_ip(None) {
            let app_name = get_app_name();
            let instance_id = format!("{app_name}-{}-{}", ip.replace('.', "-"), actual_addr.port());
            set_app_instance_id(instance_id);
        }

        let tokio_listener = tokio::net::TcpListener::from_std(tcp_listener)
            .map_err(|e| WebServerError::Socket(format!("转换为 tokio listener失败: {:#}", e)))?;

        // 启动服务
        let mut stop_web_service_receiver = stop_web_service_receiver.resubscribe();
        if let Some(https_config) = https_config.clone()
            && https_config.enabled
        {
            let handle = build_https(
                router.clone(),
                tokio_listener,
                stop_web_service_receiver,
                https_config,
            )?;
            web_service_handles.push(handle);
        } else {
            let server = axum::serve(
                tokio_listener,
                router
                    .clone()
                    // 注意：必须调用 into_make_service 才能获取客户端 IP
                    .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = stop_web_service_receiver.recv().await;
                info!("停止Axum Web服务");
            });
            let handle = tokio::spawn(async move {
                if let Err(e) = server.await {
                    error!("Axum Web服务运行异常: {:#}", e);
                }
            });
            web_service_handles.push(handle);
        }

        let actual_port = actual_addr.port();
        let ip = if bind == "0.0.0.0" {
            // 设置域名返回给外部用来健康检查
            health_check_url_prefix = Some(format!("{http_protocol}://localhost:{actual_port}"));
            "127.0.0.1"
        } else if bind == r"[::]" {
            // 设置域名返回给外部用来健康检查
            health_check_url_prefix = Some(format!("{http_protocol}://localhost:{actual_port}"));
            r"[::1]"
        } else {
            // 设置域名返回给外部用来健康检查
            if health_check_url_prefix.is_none() {
                health_check_url_prefix = Some(format!("{http_protocol}://{bind}:{actual_port}"));
            }
            &bind
        };
        info!("监听 <{actual_addr}> 成功✅  -> 🌐 {http_protocol}://{ip}:{actual_port}");
    }
    Ok((health_check_url_prefix.unwrap(), web_service_handles))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Request as ExtRequest;
    use axum::http::{Request, StatusCode};
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use tower::ServiceExt;

    async fn hello() -> &'static str {
        "ok"
    }

    fn base_router() -> Router {
        Router::new().route("/ping", get(hello))
    }

    /// 用来验证中间件执行顺序的请求扩展标记
    #[derive(Clone)]
    struct Mark;

    async fn mark(request: ExtRequest, next: Next) -> Response {
        let mut request = request;
        request.extensions_mut().insert(Mark);
        next.run(request).await
    }

    async fn require_mark(request: ExtRequest, next: Next) -> Response {
        if request.extensions().get::<Mark>().is_none() {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        next.run(request).await
    }

    fn layer_mark(router: Router) -> Router {
        router.layer(middleware::from_fn(mark))
    }

    fn layer_require_mark(router: Router) -> Router {
        router.layer(middleware::from_fn(require_mark))
    }

    fn route_layer_require_mark(router: Router) -> Router {
        router.route_layer(middleware::from_fn(require_mark))
    }

    async fn status(router: Router, path: &str) -> StatusCode {
        router
            .oneshot(
                Request::builder()
                    .uri(path)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response")
            .status()
    }

    #[tokio::test]
    async fn empty_layer_slice_keeps_router_unchanged() {
        let router = apply_router_layers(base_router(), Vec::<fn(Router) -> Router>::new());
        assert_eq!(status(router, "/ping").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn later_registered_layer_is_outer() {
        // mark 后应用 → 位于外层，先于 require_mark 执行，因此能提供标记
        let layers: [fn(Router) -> Router; 2] = [layer_require_mark, layer_mark];
        let router = apply_router_layers(base_router(), layers);
        assert_eq!(status(router, "/ping").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn earlier_registered_layer_is_inner() {
        // mark 先应用 → 位于内层，require_mark 先执行，拿不到标记
        let layers: [fn(Router) -> Router; 2] = [layer_mark, layer_require_mark];
        let router = apply_router_layers(base_router(), layers);
        assert_eq!(status(router, "/ping").await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn route_layer_keeps_unmatched_paths_404() {
        // route_layer 只包已注册路由：业务路由被拦，未知路径仍是 404
        let layers: [fn(Router) -> Router; 1] = [route_layer_require_mark];
        let router = apply_router_layers(base_router(), layers.clone());

        assert_eq!(
            status(router.clone(), "/ping").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(router, "/missing").await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plain_layer_also_wraps_fallback() {
        // 用 layer 时 axum 会连 fallback 一起包住，未知路径跟着进入中间件；
        // 这是文档里建议用 route_layer 的原因。
        let layers: [fn(Router) -> Router; 1] = [layer_require_mark];
        let router = apply_router_layers(base_router(), layers);

        assert_eq!(status(router, "/missing").await, StatusCode::UNAUTHORIZED);
    }

    fn spec(method: &'static str, template: &'static str) -> RouteSpec {
        RouteSpec { method, template }
    }

    #[test]
    fn route_specs_are_plain_method_and_template() {
        let specs = [spec("GET", "/a"), spec("POST", "/b")];
        assert_eq!(specs[0].method, "GET");
        assert_eq!(specs[1].template, "/b");
    }

    #[test]
    fn runtime_routes_are_merged_without_duplicates() {
        // 只测纯合并逻辑：`declare_route` 写的是进程级全局表，在测试里真塞一条会让
        // 同进程其他用例的「本服务恰好 N 条」断言跟着变（契约文档是按全表算的）。
        let static_specs = [
            spec("GET", "/demo/user/page"),
            spec("POST", "/demo/user/save"),
        ];
        let merged = merge_specs(
            static_specs,
            vec![
                spec("GET", "/demo/user/page"),
                spec("GET", "/msg/ws"),
                spec("GET", "/msg/ws"),
            ],
        );
        let templates: Vec<&str> = merged.iter().map(|item| item.template).collect();
        assert_eq!(
            templates,
            vec!["/demo/user/page", "/demo/user/save", "/msg/ws"],
            "重复的按首次出现保留，运行期声明排在静态清单之后"
        );
    }
}
