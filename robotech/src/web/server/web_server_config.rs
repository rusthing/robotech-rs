use crate::web::middleware::IdentityConfig;
use crate::web::HealthCheckConfig;
use crate::web::cors::CorsConfig;
use crate::web::https::HttpsConfig;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use wheel_rs::serde::{duration_serde, vec_ipnet_serde, vec_serde};
use wheel_rs::urn_utils::Urn;

/// # Web 服务器配置键
///
/// 配置文件中的 `web` 段，用于判断 Web 配置是否发生变化。
pub const WEB_SERVER_CONFIG_KEY: &str = "web";

/// # OpenAPI 文档视图（Swagger UI）的暴露方式
///
/// 契约文档本身（`/_meta/contract`、`/{service}/openapi.json`）不受这里影响，
/// 始终暴露且不落在业务中间件里；这里只决定人读的 Swagger UI 页面挂不挂、挂在哪个策略下。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenApiUiMode {
    /// 不挂载，`/swagger-ui` 直接 404
    Off,
    /// 只允许回环地址访问（默认）：生产网关打不进来，本机/跳板机可用
    #[default]
    Local,
    /// 挂在服务前缀下（`/{service}/swagger-ui`），登录要求由网关判，服务侧不拦
    Authn,
}

/// # Web 服务器配置
///
/// 用于配置 Web 服务器的监听地址、端口、端口复用、HTTPS、IP 黑白名单、
/// 访问控制 URN、CORS、健康检查，以及启动/停止相关的超时参数。
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct WebServerConfig {
    /// 绑定的IP地址
    #[serde(with = "vec_serde", default = "bind_default")]
    pub bind: Vec<String>,
    /// Web服务器的端口号(默认0)
    #[serde(default = "port_default")]
    pub port: Option<u16>,

    /// 监听地址列表(监听地址格式: ip+':'+port，例如127.0.0.1:80或\[::\]:80)
    #[serde(with = "vec_serde", default = "listen_default")]
    pub listen: Vec<String>,

    /// 是否启用端口复用(默认关闭)
    ///
    /// * 启用端口复用是为了实现无缝重启服务器，发指令重启服务器时，会在新的服务器启动完成后，才会关闭旧的服务器，达到无缝重启服务器的效果
    /// * 如果绑定监听的是随机端口，会自动禁用，因为随机端口新旧服务器的端口就不会冲突
    #[serde(default = "reuse_port_default")]
    pub reuse_port: bool,

    /// 是否启用Https(默认关闭)
    #[serde(default)]
    pub https: Option<HttpsConfig>,

    /// 只允许本地访问的URN列表(默认为空)
    #[serde(default)]
    pub local_only_urns: Vec<Urn>,

    /// 禁止访问的URN列表(默认为空)
    #[serde(default)]
    pub forbidden_urns: Vec<Urn>,

    /// ip白名单
    #[serde(default, with = "vec_ipnet_serde")]
    pub ip_white_list: Vec<IpNet>,

    /// ip黑名单
    #[serde(default, with = "vec_ipnet_serde")]
    pub ip_black_list: Vec<IpNet>,

    /// 是否启用日志(默认关闭)
    #[serde(default)]
    pub log_enabled: bool,

    /// CORS配置(不设置默认不开启)
    #[serde(default)]
    pub cors: Option<CorsConfig>,

    /// 健康检查配置(默认暴露)
    #[serde(default)]
    pub health_check: HealthCheckConfig,

    /// OpenAPI 文档视图（Swagger UI）的暴露方式(默认仅本地)
    #[serde(default)]
    pub openapi_ui: OpenApiUiMode,

    /// 网关身份头签名校验(默认关闭)
    #[serde(default)]
    pub identity: IdentityConfig,

    /// 等待新服务器启动就绪的超时时间
    #[serde(with = "duration_serde", default = "start_wait_timeout_default")]
    pub start_wait_timeout: Duration,

    /// 等待新服务器就绪时的重试间隔
    #[serde(with = "duration_serde", default = "start_retry_interval_default")]
    pub start_retry_interval: Duration,

    /// 停止旧应用进程的超时时间
    #[serde(
        with = "duration_serde",
        default = "terminate_old_app_wait_timeout_default"
    )]
    pub terminate_old_app_wait_timeout: Duration,

    /// 停止旧应用进程时的重试间隔
    #[serde(
        with = "duration_serde",
        default = "terminate_old_app_retry_interval_default"
    )]
    pub terminate_old_app_retry_interval: Duration,
}

impl Default for WebServerConfig {
    fn default() -> Self {
        Self {
            bind: bind_default(),
            port: port_default(),
            listen: listen_default(),
            reuse_port: reuse_port_default(),
            https: None,
            forbidden_urns: vec![],
            local_only_urns: vec![],
            ip_white_list: vec![],
            ip_black_list: vec![],
            log_enabled: false,
            cors: None,
            health_check: HealthCheckConfig::default(),
            openapi_ui: OpenApiUiMode::default(),
            identity: IdentityConfig::default(),
            start_wait_timeout: start_wait_timeout_default(),
            start_retry_interval: start_retry_interval_default(),
            terminate_old_app_wait_timeout: terminate_old_app_wait_timeout_default(),
            terminate_old_app_retry_interval: terminate_old_app_retry_interval_default(),
        }
    }
}

fn bind_default() -> Vec<String> {
    vec![]
}
fn port_default() -> Option<u16> {
    None
}

fn listen_default() -> Vec<String> {
    vec![]
}

fn reuse_port_default() -> bool {
    false
}

fn start_wait_timeout_default() -> Duration {
    Duration::from_secs(10)
}
fn start_retry_interval_default() -> Duration {
    Duration::from_millis(500)
}
fn terminate_old_app_wait_timeout_default() -> Duration {
    Duration::from_secs(15)
}
fn terminate_old_app_retry_interval_default() -> Duration {
    Duration::from_millis(500)
}

#[cfg(test)]
mod identity_config_tests {
    use super::*;
    use crate::web::middleware::IdentityMode;
    use config::{Config, File, FileFormat};

    fn parse(toml: &str) -> WebServerConfig {
        Config::builder()
            .add_source(File::from_str(toml, FileFormat::Toml))
            .build()
            .expect("配置解析失败")
            .get::<WebServerConfig>("web")
            .expect("web 段反序列化失败")
    }

    #[test]
    fn 未配置时身份校验关闭() {
        let config = parse("[web]\nport = 9007\n");
        assert_eq!(config.identity.mode, IdentityMode::Off);
        assert!(config.identity.effective_keys().is_empty());
    }

    #[test]
    fn 嵌套表可解析且模式与密钥都生效() {
        let config = parse(
            r#"
[web]
port = 9007

[web.identity]
mode = "enforce"
key = "gw-key"
keys = ["internal-key"]
"#,
        );
        assert_eq!(config.identity.mode, IdentityMode::Enforce);
        let keys = config.identity.effective_keys();
        assert!(keys.contains(&"gw-key".to_string()));
        assert!(keys.contains(&"internal-key".to_string()));
    }

    #[test]
    fn keys_env_从环境变量取密钥而不是写进配置() {
        // 密钥不进 toml：配置里只登记变量名，值来自部署环境
        unsafe { std::env::set_var("ROBOTECH_TEST_IDENTITY_KEY_ENV", "internal-from-env") };
        let config = parse(
            r#"
[web]
[web.identity]
mode = "enforce"
keys-env = ["ROBOTECH_TEST_IDENTITY_KEY_ENV"]
"#,
        );
        assert!(config
            .identity
            .effective_keys()
            .contains(&"internal-from-env".to_string()));
        unsafe { std::env::remove_var("ROBOTECH_TEST_IDENTITY_KEY_ENV") };
        // 变量没了就不该再出现在集合里
        assert!(config.identity.effective_keys().is_empty());
    }

    #[test]
    fn 只写模式时密钥为空() {
        let config = parse("[web]\n[web.identity]\nmode = \"audit\"\n");
        assert_eq!(config.identity.mode, IdentityMode::Audit);
    }
}
