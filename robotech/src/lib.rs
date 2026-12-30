//! # robotech
//!
//! RoboTech 平台的后端服务实现库，为 Web 应用提供 RESTful API 与业务逻辑所需的
//! 基础设施能力，涵盖配置管理、数据库访问、日志、Web 服务、微服务、消息队列等。
//!
//! ## 模块列表
//!
//! - `api`：统一响应（`Ro` / `PageRx`）、`U64` / `F64` / `Duration` 等对外包装类型、
//!   校验与脱敏（响应对象本体在 `api::ro`，分页在 `api::ro::rx`）
//! - `api_client`：HTTP API 客户端（需启用 feature `api-client`）
//! - `app`：应用级配置与生命周期管理（需启用 feature `app`）
//! - `cache`：缓存抽象（`local-cache` 本地缓存，`distributed-cache` 分布式缓存）
//! - `cfg`：配置构建与解析
//! - `cst`：常量定义
//! - `dao`：数据访问对象（完整能力需启用 feature `db`；仅启用 `api-client` 时只暴露检索参数类型）
//! - `db`：数据库连接管理（需启用 feature `db`）
//! - `env`：环境信息
//! - `identity`：身份签名原语（网关 / 服务入站 / 服务出站共用，不依赖 web feature）
//! - `keyword`：关键字查询统一口径（多关键字拆分、LIKE 转义、内存匹配）
//! - `log`：日志初始化与热更新
//! - `macros`：过程宏导出（需启用 feature `macros`）
//! - `micro_svc`：微服务能力（注册中心、配置中心、Feign 客户端等；服务治理客户端的
//!   门控是 `micro-svc-client`，不依赖 web）
//! - `mq`：消息队列（MQTT、NATS、RabbitMQ）
//! - `redis`：Redis 客户端与 Stream 工具（需启用 feature `redis`）
//! - `refresh`：刷新信号（基于 JetStream 的变更广播 + 订阅自愈，需启用 feature `refresh`）
//! - `signal`：进程信号与 PID 文件管理（需启用 feature `app`）
//! - `svc`：服务层基础设施（需启用 feature `app`）
//! - `template`：模板渲染（多引擎支持：robotech / minijinja）
//! - `tsdb`：时序数据库
//! - `web`：Web 服务（需启用 feature `web`）
//!
//! ## feature 矩阵
//!
//! 基础能力与可选能力相互正交，按需开启即可，**不会引入用不到的依赖**：
//!
//! | 场景 | features | 引入的关键依赖 |
//! |------|----------|----------------|
//! | 纯后台服务（无 Web / 无 DB，如 MQ 消费者、采集网关） | `app,macros` | 无 axum / sea-orm / utoipa |
//! | 仅需 OpenAPI schema | `app,macros,openapi` | utoipa |
//! | 仅需 sea-orm 类型互操作（`U64` / `Duration`） | `app,macros,orm` | sea-orm |
//! | 数据访问服务 | `app,macros,db` | sea-orm + sqlx |
//! | Web 服务 | `app,macros,web` | axum + utoipa + Swagger UI |
//! | 只接配置中心 / 注册中心（**非 axum 进程**，如网关、MQ 消费者） | `app,macros,config-center` | reqwest + 各注册中心 SDK，**无 axum** |
//! | 只用注册中心客户端（自行管理生命周期） | `app,macros,micro-svc-client` | reqwest + 各注册中心 SDK，**无 axum** |
//! | Feign 客户端（`*-api-client`） | `app,macros,api-client`（`feign` 会再带上注册中心） | reqwest + utoipa，**无 sea-orm / sqlx** |
//! | 完整微服务 | `app,macros,db,web,config-center,registry-center` | 全量 |
//!
//! 说明：
//! - `micro-svc-client`：服务治理客户端的**契约与实现层**，包含 `HubClient` /
//!   `ConfigCenterClient` / `RegistryCenterClient` 三个 trait、`MicroSvcConfig`
//!   配置结构，以及 Consul / Etcd / Nacos 三套实现。**不含 web**，因此网关、
//!   MQ 消费者这类不用 axum 的进程可以只拿治理能力。
//!   `config-center` 与 `registry-center` 都基于它组合：
//!   `config-center = ["micro-svc-client", "dep:toml"]`，
//!   `registry-center = ["micro-svc-client", "web"]`（保留 `web` 是为了向后兼容，
//!   实例注册需要从 web 层取监听端口与健康检查 URL）。
//!   无 `web` 时注册实例的 `port` 记 `0`、不上报 `health_check_url`，需要自行填充。
//! - `openapi`：`U8`/`U16`/`U32`/`U64`/`U128`、`Duration`、`Ro`、`RoResult`、
//!   `PageRx` 的 `ToSchema` 实现；`#[vo]` / `#[crud_dto]` / `#[dic]` 生成代码依赖它。
//!   `web` 与 `api-client` 会隐含开启。
//! - `orm`：`U64` / `Duration` 与 sea-orm `Value` / `TryGetable` / `ValueType` 的互转，
//!   以及检索参数翻译（`bean_searcher_utils` 的 `to_condition` / `apply_order_by`）
//!   所需的 sea-orm 本体。`db` 会隐含开启；不使用 `db` 但需要该能力的
//!   `*-api` crate（`server` feature）可单独开启 `robotech/orm`。
//!   `api-client` **不**开启 `orm`，因此 feign 客户端只解析/序列化检索参数，不引入 sea-orm。
//!
//! `api` 模块本身已重新导出 `api::ro` 与 `api::ro::rx` 的公共项（响应对象与分页）。

pub mod api;
#[cfg(feature = "api-client")]
pub mod api_client;
#[cfg(feature = "app")]
pub mod app;
pub mod cache;
pub mod cfg;
pub mod cst;
// 检索参数类型（`bean_searcher_utils`）不依赖数据库连接，因此在 feign 客户端侧同样需要可用
#[cfg(any(feature = "db", feature = "api-client"))]
pub mod dao;
#[cfg(feature = "db")]
pub mod db;
pub mod env;
/// 关键字查询统一口径（多关键字拆分 / 转义 / 匹配），全站共用，不依赖数据库特性。
pub mod keyword;
// 身份签名原语：`http` 只为 web 与 api-client 打开，两个特性都没开时不编译
#[cfg(any(feature = "web", feature = "api-client"))]
pub mod identity;
pub mod log;
#[cfg(feature = "macros")]
pub mod macros;
pub mod micro_svc;
pub mod mq;
// 刷新主题类型（`RefreshSubject`）不依赖 NATS，命名常量在 api crate 里也要用，
// 因此模块常驻；`subscribe` / `publish` 等实现按 `nats` feature 门控。
#[cfg(feature = "redis")]
pub mod redis;
pub mod refresh;
#[cfg(feature = "app")]
pub mod signal;
#[cfg(feature = "app")]
pub mod svc;
pub mod template;
pub mod tsdb;
#[cfg(feature = "web")]
pub mod web;
