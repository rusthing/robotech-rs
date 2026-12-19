//! `robotech-macros` 是 proc-macro crate：它的宏不能像普通库那样在自身 doctest 里
//! `use` 进来，展开结果又依赖 `robotech` 运行时提供的类型与 derive。因此本 crate
//! 的文档示例都是**语法示意**，统一标为 `rust,ignore`，不参与编译。
//! 「宏展开确实能编译」由 `robotech-tests/tests/` 和各业务仓的集成测试保证 ——
//! 改宏时跑 `cargo test --workspace`，不要把这里的示例当成编译保护。

mod api_client;
mod bootstrap;
mod dao;
mod db;
mod dic;
mod dto;
mod feign;
mod log;
mod sort;
mod svc;
mod vo;
mod web;

use crate::api_client::api_client_macro;
use crate::bootstrap::{BootstrapArgs, bootstrap_macro};
use crate::dao::{DaoArgs, dao_macro};
use crate::db::MigrateArgs;
use crate::dic::dic_macro;
use crate::dto::{CrudDtoArgs, crud_dto_macro};
use crate::feign::feign_macro;
use crate::log::{LogCallArgs, log_call_macro};
use crate::sort::{SortableArgs, sortable_macro};
use crate::svc::{DbUnwrapArgs, SvcArgs, db_unwrap_macro, svc_macro};
use crate::vo::{VoArgs, vo_macro};
use crate::web::{ApiDocArgs, CtrlArgs, RouterArgs, api_doc_macro, ctrl_macro, router_macro};
use proc_macro::TokenStream;
use syn::{DeriveInput, ItemEnum, ItemFn, ItemStruct, parse_macro_input};

/// 属性宏：在进入方法时使用 log 库记录方法名、参数及参数值
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// // 使用默认 debug 级别
/// #[log_call]
/// fn add(a: i32, b: i32) -> i32 {
///     a + b
/// }
///
/// // 指定日志级别
/// #[log_call(level = info)]
/// fn process(data: &str) {
///     // ...
/// }
///
/// #[log_call(level = warn)]
/// fn risky_operation() {
///     // ...
/// }
/// ```
///
/// 支持的日志级别: trace, debug (默认), info, warn, error
#[proc_macro_attribute]
pub fn log_call(args: TokenStream, input: TokenStream) -> TokenStream {
    // 解析属性参数
    let args = parse_macro_input!(args as LogCallArgs);
    let input = parse_macro_input!(input as ItemFn);
    log_call_macro(args, input).into()
}

/// 过程宏：在异步函数中生成数据库迁移代码
///
/// 调用时需要传入一个保存数据库连接地址字符串的变量名（支持 MySQL、PostgreSQL、
/// SQLite），宏会在调用位置展开为连接数据库并执行迁移的代码，并根据数据库类型
/// 自动选择对应的迁移目录（`migrations/mysql`、`migrations/pgsql`、`migrations/sqlite`）。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// async fn migrate_db(db_url: String) -> anyhow::Result<()> {
///     db_migrate!(db_url);
///     Ok(())
/// }
/// ```
#[proc_macro]
pub fn db_migrate(args: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as MigrateArgs);
    db::db_migrate_macro(args).into()
}

/// 过程宏：生成微服务应用的 `main()` 函数和 CLI 参数定义
///
/// 消除各项目 `main.rs` 中的重复模板代码。宏展开后会生成完整的 `Args` 结构体
/// （基于 clap）和 `main()` 函数（包含配置加载、信号管理、微服务注册、优雅退出等）。
///
/// 使用者需在同一文件中定义 `setup` 函数来完成项目特有的初始化逻辑。
///
/// # 使用示例
/// ```ignore
/// use robotech::bootstrap;
/// use my_svr::config::AppConfig;
/// use robotech::macros::log_call;
///
/// bootstrap!(AppConfig);
///
/// #[log_call]
/// async fn setup(
///     app_config: &Arc<AppConfig>,
///     changed: &Option<HashMap<String, Value>>,
///     port: Option<u16>,
///     old_pid: Option<u32>,
/// ) -> Result<(), anyhow::Error> {
///     // 项目特有的初始化逻辑
///     Ok(())
/// }
/// ```
#[proc_macro]
pub fn bootstrap(args: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as BootstrapArgs);
    bootstrap_macro(args).into()
}

/// 属性宏：为XxxDto结构体自动生成XxxAddDto、XxxModifyDto、XxxSaveDto
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[crud_dto]
/// pub struct OssBucketDto {
///     /// 名称
///     pub name: String,
///     /// 备注
///     pub remark: Option<String>,
/// }
/// ```
///
/// 上述代码会被展开为三个结构体：
/// - OssBucketAddDto（带验证）
/// - OssBucketModifyDto（不带验证）
/// - OssBucketSaveDto（不带验证）
#[proc_macro_attribute]
pub fn crud_dto(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as CrudDtoArgs);
    let input = parse_macro_input!(input as ItemStruct);
    crud_dto_macro(args, input).into()
}

/// 属性宏：为 VO 结构体自动生成标准属性
///
/// 此宏会自动为 VO 结构体添加以下属性和派生宏：
/// - `#[skip_serializing_none]` - 跳过空字段序列化
/// - `#[derive(o2o, ToSchema, Debug, Serialize, Clone)]` - 必要的派生宏
/// - `#[from_owned(Model)]` - o2o 转换配置
/// - `#[serde(rename_all = "camelCase")]` - 驼峰命名
/// - `#[serde_as]` - serde_with 支持
///
/// 同时会自动为无符号整型字段添加：
/// - `#[from(~ as u64)]` 或 `#[from(~.to_string())]` - 根据字段名自动判断
/// - `#[serde_as(as = "String")]` - 避免 JS 精度丢失
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[vo]
/// pub struct StudentVo {
///     /// ID
///     pub id: u64,
///     /// 名称
///     pub name: String,
///     /// 备注
///     pub remark: Option<String>,
/// }
/// ```
///
/// 上述代码会被展开为：
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[skip_serializing_none]
/// #[derive(o2o, ToSchema, Debug, Serialize, Clone)]
/// #[from_owned(Model)]
/// #[serde(rename_all = "camelCase")]
/// #[serde_as]
/// pub struct StudentVo {
///     /// ID
///     #[from(~ as u64)]
///     #[serde_as(as = "String")]
///     pub id: u64,
///     /// 名称
///     pub name: String,
///     /// 备注
///     pub remark: Option<String>,
/// }
/// ```
#[proc_macro_attribute]
pub fn vo(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as VoArgs);
    let input = parse_macro_input!(input as DeriveInput);
    vo_macro(args, input).into()
}

/// 属性宏：为DAO结构体生成标准的CRUD方法
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// // 生成所有方法
/// #[dao(all)]
/// pub struct MyDao;
///
/// // 选择性生成方法
/// #[dao(insert, update, get_by_id)]
/// pub struct MyDao;
///
/// // 只生成查询方法
/// #[dao(get_by_id)]
/// pub struct MyDao;
/// ```
///
/// 支持的方法选项:
/// - insert: 生成插入方法
/// - update: 生成更新方法
/// - delete: 生成删除方法
/// - get_by_id: 生成根据ID查询方法
/// - all: 生成所有方法
#[proc_macro_attribute]
pub fn dao(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as DaoArgs);
    let input = parse_macro_input!(input as ItemStruct);
    dao_macro(args, input).into()
}

/// 属性宏：为Service查询方法生成标准结构
///
/// 此宏会自动处理数据库连接逻辑，用户只需编写返回语句
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[db_unwrap]
/// pub async fn get_by_name<C>(name: &str, db: Option<&C>) -> Result<Ro<OssBucketVo>, SvcError>
/// where
///     C: ConnectionTrait,
/// {
///     let one = OssBucketDao::get_by_name(name, db).await?;
///     Ok(
///         Ro::success("查询成功".to_string())
///             .extra(one.map(|value| OssBucketVo::from(value))),
///     )
/// }
/// ```
/// 注意：用户代码中应该包含完整的返回逻辑
#[proc_macro_attribute]
pub fn db_unwrap(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as DbUnwrapArgs);
    let input = parse_macro_input!(input as ItemFn);
    db_unwrap_macro(args, input).into()
}

/// 属性宏：为以 `Svc` 结尾的结构体自动生成标准 CRUD 方法
///
/// 该宏会解析结构体名称（必须是 `XxxSvc` 形式的大驼峰命名），为结构体生成
/// `add`、`modify`、`save`、`upsert`、`sync`、`del_by_id`、`del_by_query_dto`、`get_by_id`、
/// `get_by_query_dto`、`count_by_query_dto`、`list_by_query_dto`、`page_by_query_dto` 以及对应的
/// Ex 版本（附带关联表信息）等方法。生成的方法内部调用对应的 `XxxDao`，
/// 返回 `Ro<Vo>`、`Ro<ExVo>`、`Ro<PageRx<Vo>>` 等统一响应格式。
///
/// `count_by_query_dto` 按与列表一致的查询条件只做一次 `count(*)`，
/// `QueryDto` 中的分页/排序字段被忽略，返回 `Ro<U64>`（extra 为数量）。
///
/// `sync` 是单向同步：id 不存在时插入（首次复制），存在时只在
/// 「存储的 `update_ms` < 传入 `update_ms`」时才真正改写，否则（本地更新或
/// 版本相同）影响 0 行、不报错——用于多源同步时只接受比本地更新的写入。
/// 审计字段（`creater_id`/`create_ms`/`updater_id`/`update_ms`）来自请求体。
/// 返回 `Ro<u64>`（受影响行数）。
///
/// 使用前提：项目中需存在与结构体名称对应的 `dto`、`dao`、`mo`、`vo` 模块。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[svc]
/// pub struct OssBucketSvc;
/// ```
#[proc_macro_attribute]
pub fn svc(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as SvcArgs);
    let input = parse_macro_input!(input as ItemStruct);
    svc_macro(args, input).into()
}

/// 属性宏：为 `XxxSvc` 自动接上「排序值由服务端维护」的全部钩子
///
/// 生成 4 个模块内钩子（新增取组内末尾、修改忽略客户端排序值并按需重算新旧两组、
/// 删除后同组前移、批量删除整组重算），并给结构体补上对应的 `#[svc(...)]`。
/// 业务侧只需要一行标注；排序算法与 SQL 由 `robotech::dao::sort` 统一提供。
///
/// 支持参数：
/// - `kind = "flat" | "tree"`（默认 `flat`）
/// - `table = "表名"`（必填）
/// - 平铺：`group = "分组列"`、`sort = "排序列"`、`max = 上限`
/// - 树形：`scope = "外层隔离列"`、`parent = "父编码字段"`、`code = "树编码列"`、
///   `max_length = 最大长度`、`max_siblings = 同父最大兄弟数`
/// - 通用：`id = "主键列"`
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[sortable(kind = "flat", table = "adm_role", group = "group_id")]
/// pub struct AdmRoleSvc;
///
/// #[sortable(kind = "tree", table = "adm_menu", scope = "app_id")]
/// pub struct AdmMenuSvc;
/// ```
#[proc_macro_attribute]
pub fn sortable(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as SortableArgs);
    let input = parse_macro_input!(input as ItemStruct);
    sortable_macro(args, input).into()
}

/// 属性宏：为以 `Ctrl` 结尾的结构体自动生成标准 CRUD Web 处理器
///
/// 该宏会解析结构体名称（必须是 `XxxCtrl` 形式的大驼峰命名），为结构体生成
/// 一组 axum handler 方法（`add`、`modify`、`save`、`upsert`、`sync`、`del_by_id`、`get_by_id`、
/// `get_by_query_dto`、`count_by_query_dto`、`list_by_query_dto`、`page_by_query_dto` 及 Ex 版本），
/// 每个方法带有 `#[utoipa::path]`、`#[debug_handler]`、`#[log_call]` 属性，
/// 内部调用对应的 `XxxSvc` 并返回 `Json<Ro<...>>` 格式响应。
///
/// 使用前提：项目中需存在与结构体名称对应的 `dto`、`svc`、`vo` 模块。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[ctrl]
/// pub struct OssBucketCtrl;
/// ```
#[proc_macro_attribute]
pub fn ctrl(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as CtrlArgs);
    let input = parse_macro_input!(input as ItemStruct);
    ctrl_macro(args, input).into()
}

/// 属性宏：为以 `Router` 结尾的结构体生成路由注册函数
///
/// 该宏会解析结构体名称（必须是 `XxxRouter` 形式的大驼峰命名），生成
/// `build_router` 函数，并通过 `linkme::distributed_slice` 注册到
/// `robotech::web::ROUTER_SLICE` 全局路由切片，实现路由的分布式收集。
///
/// 支持以下参数：
/// - `crud`：自动注册基于 `XxxCtrl` 的完整 CRUD 路由（增删改查、分页、Ex 等）
/// - `routes[(path, method(handler)), ...]`：自定义路由列表（注意是 `routes[...]`，没有等号）
///
/// `method(handler)` 后面允许接 `.layer(...)` / `.route_layer(...)` / `.with_state(...)`
/// 这类不改变 HTTP 方法集合的链式调用；会新增方法的链式调用（如 `.put(...)`）必须拆成
/// 两条路由，否则路由模板清单会漏登记方法。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[router(crud, routes[("/hello", get(hello))])]
/// pub struct OssBucketRouter;
/// ```
#[proc_macro_attribute]
pub fn router(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as RouterArgs);
    let input = parse_macro_input!(input as ItemStruct);
    router_macro(args, input).into()
}

/// 属性宏：为以 `ApiDoc` 结尾的结构体生成 OpenAPI 文档聚合
///
/// 该宏会解析结构体名称（必须是 `XxxApiDoc` 形式的大驼峰命名），生成一个
/// 派生 `utoipa::OpenApi` 的文档结构体，并通过 `linkme::distributed_slice`
/// 注册到 `robotech::web::API_DOC_SLICE`，与服务内其余模块合并成一份服务级契约文档
/// （`/{service}/openapi.json`）。模块本身不再拥有对外地址。
///
/// 宏参数为逗号分隔的 OpenAPI path 标识符列表（对应 `XxxCtrl` 中由
/// `#[utoipa::path]` 标注的接口函数名），不可省略。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[api_doc(add, modify, get_by_id, page_by_query_dto)]
/// pub struct OssBucketApiDoc;
/// ```
#[proc_macro_attribute]
pub fn api_doc(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as ApiDocArgs);
    let input = parse_macro_input!(input as ItemStruct);
    api_doc_macro(args, input).into()
}

/// 属性宏：为 API Client 聚合结构体生成 static、getter 和 setup 函数
///
/// 该宏会解析结构体名称（必须是 `XxxApiClient` 形式），根据命名字段列表生成
/// setup 函数，自动从 `apis_config` 中获取对应key的 `ApiClientConfig`，
/// 为每个字段创建对应的 `XxxApiClient` 实例。
///
/// - config key 由结构体名称推导：`MsgApiClient` → `"msg"`，`OssApiClient` → `"oss"`
/// - 生成的 getter 和 setup 函数命名也据此推导：`get_msg_api_client()`、`setup_msg_api_client()`
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// #[api_client]
/// pub struct OssApiClient {
///     pub file_client: OssFileApiClient,
/// }
/// ```
#[proc_macro_attribute]
pub fn api_client(_args: TokenStream, input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as ItemStruct);
    api_client_macro(input).into()
}

/// 属性宏：为 Feign API 客户端结构体自动生成 `build_headers` 辅助方法
///
/// 该宏会为包装了 `FeignApiClient` 的结构体生成一个 `build_headers` 方法，
/// 用于构建包含当前用户 ID 的请求头，避免在每个方法中重复编写 header 构建逻辑。
///
/// # 使用示例
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// use robotech::macros::feign_client;
///
/// #[feign_client]
/// pub struct OssFileApiClient {
///     client: FeignApiClient,
/// }
/// ```
///
/// 展开后会生成：
/// ```rust,ignore
/// // 语法示意，不参与编译（见 crate 文档：编译覆盖在 robotech-tests/tests/）
/// impl OssFileApiClient {
///     fn build_headers(
///         current_user_id: u64,
///     ) -> Result<HeaderMap, ApiClientError> {
///         // ... 构建包含 USER_ID_HEADER_NAME 的 HeaderMap
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn feign(_args: TokenStream, input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as ItemStruct);
    feign_macro(input).into()
}

/// 属性宏：把「字典枚举」的全部样板实现一次性生成
///
/// Rust 默认把 C 风格枚举序列化成**变体名字符串**（`FixedRate` → `"FixedRate"`），
/// 这与字典枚举的语义不符 —— 枚举在库里是 `INT2`、注释写着 `0=手动分派, 1=cron...`，
/// 只有 HTTP 层是字符串，等于同一条数据有两套表示，而且改个变体名就成了破坏性变更。
///
/// `#[dic]` 会把序列化统一成**变体判别式（整数）**，并把 OpenAPI schema 也描述成整数，
/// 同时把每个字典枚举都要手写一遍的样板代码全部生成出来。
///
/// 生成的实现：
/// - `serde::Serialize`：输出 `i16` 判别式；
/// - `serde::Deserialize`：只接受整数，非法值直接报错（不静默回落到默认变体）；
/// - `utoipa::PartialSchema` + `utoipa::ToSchema`：schema 为 `integer`，
///   description 带上 `值=变体名` 对照表，Swagger 上依然可读；
/// - `X::value()` / `X::from_i16()`：整数与枚举互转（`from_i16` 越界返回 `None`）；
/// - `From<X> for i16` / `From<X> for Option<i16>`：无损转换；
/// - `sea_orm::TryGetable` / `sea_orm::sea_query::ValueType`（`feature = "server"` 下）：
///   非法值一律报错，不静默回落。
///
/// **只有写了 `#[dic(default = 变体名)]` 才会额外生成**（这一组是有损转换，
/// 都需要兜底变体）：
/// - `Default`：取参数指定的变体；
/// - `From<i16> for X`：越界回落 `Default`。
///
/// **故意不生成 `From<Option<i16>> for X`**（`None → Default`）—— 那是把数据库 NULL
/// 静默解释成某个状态的入口（「本来没值的变成有值」）。`#[vo]` 给可空列生成的转换是
/// `#[from(~.map(|v| v.into()))]`（VO 字段写 `Option<枚举>`），只用 `From<i16>`、
/// `None` 原样保留；VO 字段写非 `Option` 时源头是 `Option<i16>` 就缺 impl 报编译错，
/// 逼作者改成 `Option<枚举>`。**编译不过也比丢信息好。**
/// 即：**列可空 ⇒ VO 字段必须写 `Option<枚举>`。**
///
/// 不写 `default` 参数就不生成 `Default` —— 避免把「变体书写顺序」当成默认值的隐式约定。
/// 注意 `#[vo]` 对枚举字段生成的是 `#[from(~.into())]`（`i16` → 枚举），
/// 所以**凡是被 VO 使用的字典枚举都必须写 `default`**。
///
/// # 使用示例
/// ```ignore
/// use robotech::macros::dic;
///
/// // 不需要 Default / From<i16>：不写 default 参数
/// #[dic]
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AsRefStr, Display, EnumString)]
/// #[strum(serialize_all = "kebab-case")]
/// pub enum JobType {
///     /// 手动分派
///     Manual = 0,
///     /// cron 表达式
///     Cron = 1,
/// }
///
/// // 需要 Default / From<i16>：显式指定默认变体
/// #[dic(default = Unassigned)]
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, AsRefStr, Display, EnumString)]
/// #[strum(serialize_all = "kebab-case")]
/// pub enum ConnectorStatus {
///     Running = 0,
///     Unassigned = 3,
/// }
/// ```
///
/// 派生列表里不需要（也建议不要）再写 `Serialize` / `Deserialize` / `ToSchema` / `Default`，
/// 宏会自动摘掉它们避免实现冲突。
///
/// 约束：只支持 C 风格枚举（单元变体）；判别式必须是整数字面量且在 `i16` 范围内。
#[proc_macro_attribute]
pub fn dic(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as crate::dic::DicArgs);
    let input = parse_macro_input!(input as ItemEnum);
    dic_macro(args, input).into()
}
