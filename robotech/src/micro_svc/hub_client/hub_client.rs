use wheel_rs::ipnet_utils::get_local_ip;

use crate::cfg::CfgError;
use crate::log::redact_debug;
use crate::env::{APP_ENV, AppEnv, EnvError, get_app_instance_id};
use crate::micro_svc::hub_client_config::HubClientConfig;
use crate::micro_svc::{ConfigCenterClient, ConfigCenterConfig, ConfigItem, ConfigKey};
use crate::micro_svc::{ConsulClient, EtcdClient, MicroSvcConfig, NacosClient};
use crate::micro_svc::{
    RegistryCenterClient, RegistryCenterConfig, RegistryCenterError, RegistryKey, ServiceInstance,
};
#[cfg(feature = "web")]
use crate::web::{get_health_check_uri, get_health_check_url_http_protocol, get_web_listen_port};
use arc_swap::ArcSwapOption;
use config::FileFormat;
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// 刷新作用域在配置中心使用的 data_id 默认值。
pub const REFRESH_SCOPE_DATA_ID: &str = "refresh-scope.toml";

static HUB_CLIENT: ArcSwapOption<HubClient> = ArcSwapOption::const_empty();

static RETRY_NEW_HUB_CLIENT_JOIN_HANDLE: ArcSwapOption<JoinHandle<()>> =
    ArcSwapOption::const_empty();

/// 初始化全局 Hub 客户端并注册到注册中心。
///
/// 先注销旧服务实例，再按配置创建新的 `HubClient`；创建失败或注册中心暂不可用时，
/// 会在后台每 5 秒重试创建，直到成功。
pub async fn setup_hub_client(micro_svc_config: MicroSvcConfig) {
    // 配置里可能带认证信息，打日志前先脱敏
    info!("setup hub client...: {}", redact_debug(&format!("{micro_svc_config:?}")));
    // 先注销旧服务
    #[cfg(feature = "registry-center")]
    if let Ok(hub_client) = get_hub_client().as_ref() {
        if let Err(e) = hub_client.deregister().await {
            warn!("deregister failed: {e:?}");
        }
    }

    // 新建hub_client
    match HubClient::new(micro_svc_config.clone()).await {
        Ok(hub_client) => {
            #[cfg(feature = "registry-center")]
            if hub_client.registry_key.is_some() && hub_client.registry.is_none() {
                start_new_hub_client_loop(micro_svc_config);
            }
            HUB_CLIENT.store(Some(Arc::new(hub_client)));
        }
        Err(e) => {
            error!("failed to register hub client: {e:?}");
            start_new_hub_client_loop(micro_svc_config);
        }
    }
}

fn start_new_hub_client_loop(micro_svc_config: MicroSvcConfig) {
    // 停止旧的重试新建客户端的任务
    if let Some(join_handle) = RETRY_NEW_HUB_CLIENT_JOIN_HANDLE.load_full() {
        join_handle.abort();
    }

    let micro_svc_config_clone = micro_svc_config.clone();
    let join_handle = tokio::spawn(async move {
        loop {
            match HubClient::new(micro_svc_config_clone.clone()).await {
                Ok(hub_client) => {
                    if hub_client.registry.is_some() {
                        HUB_CLIENT.store(Some(Arc::new(hub_client)));
                        return;
                    }
                }
                Err(e) => {
                    error!("failed to register hub client: {e:?}");
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    RETRY_NEW_HUB_CLIENT_JOIN_HANDLE.store(Some(Arc::new(join_handle)));
}

/// 注销当前服务实例并清空全局 Hub 客户端。
pub async fn drop_hub_client() {
    #[cfg(feature = "registry-center")]
    if let Ok(hub_client) = get_hub_client().as_ref() {
        if let Err(e) = hub_client.deregister().await {
            warn!("deregister failed: {e:?}");
        }
    }
    HUB_CLIENT.store(None);
}

/// 获取全局 Hub 客户端。
///
/// ## 错误
/// 尚未调用 `setup_hub_client` 或初始化失败时返回 `CfgError::NotInit`。
pub fn get_hub_client() -> Result<Arc<HubClient>, CfgError> {
    HUB_CLIENT
        .load_full()
        .ok_or(CfgError::NotInit("HUB_CLIENT not initialized".to_string()))
}

/// 拉取配置中心中所有已配置的配置项（公共配置 + 应用配置）。
///
/// 与 [`fetch_configs`] 的区别：这里保持「全有或全无」语义，缺任何一个必需项
/// 就返回错误。只关心「有没有齐」的调用方用它；要把拿到的配置先用起来、再
/// 单独处理缺失项的调用方用 [`fetch_configs`]。
///
/// ## 错误
/// 后端拉取失败且本地快照也不存在时返回 `CfgError`。
pub async fn get_configs() -> Result<Vec<ConfigItem>, CfgError> {
    let hub_client = get_hub_client()?;
    let config = hub_client.get_configs().await?;
    info!("get config center config: {:?}", config);
    Ok(config)
}

/// 拉取配置中心配置，**按配置项**返回结果（缺项不丢整批）。
///
/// 详见 [`HubClient::fetch_configs`]。
///
/// ## 错误
/// 仅当配置中心客户端不可用时返回 `CfgError::NotInit`；单个配置项缺失不报错，
/// 记在 [`ConfigFetchOutcome::missing`] 里由调用方决定怎么处理。
pub async fn fetch_configs() -> Result<ConfigFetchOutcome, CfgError> {
    let hub_client = get_hub_client()?;
    hub_client.fetch_configs().await
}

/// 发现指定服务的所有健康实例。
///
/// `namespace` / `group` 用于覆盖 HubClient 自身的 namespace/group：
/// - 传入 `Some(v)` 使用指定值
/// - 传入 `None` 回退到 HubClient 自身的配置
///
/// ## 错误
/// 注册中心未配置或后端请求失败时返回 `CfgError::NotInit`。
pub async fn discover_service(
    svc_name: &str,
    namespace: Option<String>,
    group: Option<String>,
) -> Result<Vec<ServiceInstance>, CfgError> {
    let hub_client = get_hub_client()?;
    hub_client
        .discover(svc_name, namespace, group)
        .await
        .map_err(|e| CfgError::NotInit(format!("discover service failed: {e:?}",)))
}

/// 列出注册中心里指定 namespace / group 下的全部服务名。
///
/// 不支持枚举的后端返回空列表（调用方可降级为手输服务名）。
///
/// `namespace` / `group` 用于覆盖 HubClient 自身的 namespace/group：
/// - 传入 `Some(v)` 使用指定值
/// - 传入 `None` 回退到 HubClient 自身的配置
///
/// ## 错误
/// 注册中心未配置或后端请求失败时返回 `CfgError::NotInit`。
pub async fn list_services(
    namespace: Option<String>,
    group: Option<String>,
) -> Result<Vec<String>, CfgError> {
    let hub_client = get_hub_client()?;
    hub_client
        .list_services(namespace, group)
        .await
        .map_err(|e| CfgError::NotInit(format!("list services failed: {e:?}")))
}

/// 向配置中心写入（创建或更新）一个配置项。
///
/// 写入后，所有 watch 该 key 的实例会自动感知变更，触发热更新链路。
///
/// ## 参数
/// - `key`: 配置项定位信息（namespace + group + data_id）
/// - `content`: 配置内容原文
///
/// ## 错误
/// Hub 客户端未初始化或后端写入失败时返回 `CfgError`。
pub async fn set_config(key: &ConfigKey, content: &str) -> Result<(), CfgError> {
    let hub_client = get_hub_client()?;
    hub_client.set_config(key, content).await
}

/// 更新 `refresh-scope.toml` 中某一个字段的值。
///
/// 内部先 fetch `refresh-scope.toml` 的当前 TOML 内容，修改指定字段后写回；
/// 其他字段保持不变。写入后自动触发 watch 链路，所有实例热更新。
///
/// ## 参数
/// - `scope_name`: 作用域名，对应 TOML 字段名（如 `"msg-cache"`）
/// - `value`: 新值（通常用时间戳）
///
/// ## 错误
/// Hub 客户端未初始化或写入失败时返回 `CfgError`。
#[cfg(feature = "config-center")]
pub async fn set_refresh_scope(scope_name: &str, value: &str) -> Result<(), CfgError> {
    let hub_client = get_hub_client()?;
    hub_client.set_refresh_scope(scope_name, value).await
}

/// 订阅所有配置项的变更，配置变化时调用 `on_change` 回调（含公共配置）。
///
/// ## 参数
/// - `on_change`：配置变更时执行的异步回调，返回 `anyhow::Result<()>`。
///
/// ## 错误
/// Hub 客户端未初始化或配置项列表为空时返回 `CfgError`。
pub async fn watch_config_changed<F, Fut>(on_change: F) -> Result<(), CfgError>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let hub_client = get_hub_client().map_err(|e| {
        CfgError::NotInit(format!("hub client not initialized: {:?}", e).to_string())
    })?;

    hub_client.watch_config_changed(on_change).await
}

/// 启动后台注册循环：定期向注册中心上报当前实例。
///
/// 注册成功则按 `refresh_interval` 周期续报，失败则按 `retry_interval` 重试；
/// Hub 客户端尚未初始化时每 5 秒探测一次。
pub async fn register_micro_svc() {
    tokio::spawn(async move {
        loop {
            if let Ok(hub_client) = get_hub_client().as_ref() {
                let retry_interval = hub_client.retry_interval;
                let refresh_interval = hub_client.refresh_interval;
                match hub_client.register().await {
                    Ok(()) => tokio::time::sleep(refresh_interval).await,
                    Err(e) => {
                        warn!("register failed: {e:?}, retry in {retry_interval:?}");
                        tokio::time::sleep(retry_interval).await;
                    }
                }
            } else {
                tokio::time::sleep(Duration::from_secs(5)).await;
            };
        }
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConfigSnapshot {
    format: String,
    content: String,
}

/// 一次配置拉取的结果。
///
/// 关键点：**不再因为某一项缺失而丢弃整批**。以前只要有任何一个 key 拉不到，
/// 调用方就整批跳过配置中心的配置、静默用本地文件，表现是「改了几份配置都没生效」，
/// 却只在启动日志里留一行 warning。现在拿到的先用，缺的单独列出来。
#[derive(Debug, Default)]
pub struct ConfigFetchOutcome {
    /// 拉到的（或从本地快照回退来的）配置项，顺序与配置列表一致
    pub items: Vec<ConfigItem>,
    /// 必需但既拉不到、也没有本地快照的配置项（data_id）
    pub missing: Vec<String>,
    /// 本服务的配置项（`{svc_name}.{format}`）是否缺失
    ///
    /// 单独标出来是因为它最危险：缺了它等于「这个服务在配置中心里不存在」，
    /// 服务会拿着镜像里的本地配置跑起来，和运维在 KV 里看到的东西完全无关。
    pub app_missing: bool,
}

/// 配置中心与注册中心的统一门面客户端。
///
/// 内部持有配置中心客户端、注册中心客户端、配置项列表、快照目录等信息，
/// 把不同后端（Consul / Etcd / Nacos）的差异吸收在实现内部，向业务层提供
/// 一致的配置拉取/订阅、服务注册/注销/发现接口。
pub struct HubClient {
    config: Option<Arc<dyn ConfigCenterClient>>,
    config_keys: Option<Vec<ConfigKey>>,
    /// 允许缺失的配置项（data_id）：拉不到就跳过，不参与「必需项缺失」判定
    optional_configs: Vec<String>,
    /// 本服务的配置项 data_id，用于判定「这个服务在配置中心里有没有配置」
    app_config_data_id: String,
    snapshot_dir: Option<PathBuf>,
    registry: Option<Arc<dyn RegistryCenterClient>>,
    registry_key: Option<RegistryKey>,
    registry_sub_net: Option<IpNet>,
    service_instance: OnceLock<ServiceInstance>,
    retry_interval: Duration,
    refresh_interval: Duration,
    join_handles: Mutex<Vec<JoinHandle<()>>>,
    /// 是否已经注册过配置变更 watch
    ///
    /// 配置 reload 完成后会重新注册 watch。HubClient 未重建时旧 watch 仍然活着，
    /// 若不加这道判断，每热更新一次就会多注册一套 watch。重建后的新客户端
    /// 该标志初始为 false，会正常注册。
    config_watch_registered: AtomicBool,
    /// 创建本客户端时使用的微服务配置指纹（序列化结果）
    ///
    /// 配置热更新会重新走一遍配置构建，如果 `micro-svc` 段没有变化就不应该重建
    /// 客户端——重建意味着先注销再注册服务实例，并把所有配置 watch 任务中断。
    config_fingerprint: String,
}

impl Drop for HubClient {
    fn drop(&mut self) {
        info!("drop hub client...");
        for handle in self.join_handles.get_mut().unwrap().drain(..) {
            handle.abort();
        }
    }
}

impl HubClient {
    /// 根据微服务配置创建 HubClient。
    ///
    /// 按配置中存在的后端（consul / etcd / nacos）构建客户端，构建失败时记录告警
    /// 并继续（后续可回退到本地快照）；三个后端都未配置时返回 `CfgError::NotInit`。
    pub async fn new(micro_svc_config: MicroSvcConfig) -> Result<Self, CfgError> {
        let config_fingerprint = serde_json::to_string(&micro_svc_config).unwrap_or_default();

        let branch = {
            if let Some(consul_config) = micro_svc_config.clone().consul {
                let client = ConsulClient::new(micro_svc_config.clone())
                    .map_err(|e| {
                        warn!(
                            "failed to create consul client: {e:?}, will use snapshot if available",
                        );
                        e
                    })
                    .ok();
                build_branch(
                    &consul_config.hub_client,
                    &micro_svc_config,
                    &consul_config.config,
                    &consul_config.registry,
                    client,
                )?
            } else if let Some(etcd_config) = micro_svc_config.clone().etcd {
                let client = EtcdClient::new(micro_svc_config.clone())
                    .await
                    .map_err(|e| {
                        warn!(
                            "failed to create etcd client: {e:?}, will use snapshot if available",
                        );
                        e
                    })
                    .ok();
                build_branch(
                    &etcd_config.hub_client,
                    &micro_svc_config,
                    &etcd_config.config,
                    &etcd_config.registry,
                    client,
                )?
            } else if let Some(nacos_config) = micro_svc_config.clone().nacos {
                let client = NacosClient::new(micro_svc_config.clone())
                    .await
                    .map_err(|e| {
                        warn!(
                            "failed to create nacos client: {e:?}, will use snapshot if available",
                        );
                        e
                    })
                    .ok();
                build_branch(
                    &nacos_config.hub_client,
                    &micro_svc_config,
                    &nacos_config.config,
                    &nacos_config.registry,
                    client,
                )?
            } else {
                Err(CfgError::NotInit(
                    "no config center client available".to_string(),
                ))?
            }
        };
        Ok(Self {
            config: branch.config_center_client,
            registry: branch.registry_center_client,
            config_keys: branch.config_keys,
            optional_configs: branch.optional_configs,
            app_config_data_id: branch.app_config_data_id,
            snapshot_dir: branch.snapshot_dir,
            registry_key: branch.registry_key,
            registry_sub_net: branch.ip_net,
            service_instance: OnceLock::new(),
            retry_interval: branch.retry_interval,
            refresh_interval: branch.refresh_interval,
            join_handles: Mutex::new(Vec::new()),
            config_watch_registered: AtomicBool::new(false),
            config_fingerprint,
        })
    }

    /// # 判断微服务配置是否与当前客户端一致
    ///
    /// 配置热更新时用于决定是否需要重建客户端：一致时应直接复用，
    /// 避免无谓的「注销 + 重新注册服务实例」以及 watch 任务中断。
    pub fn matches_micro_svc_config(&self, micro_svc_config: &MicroSvcConfig) -> bool {
        serde_json::to_string(micro_svc_config)
            .map(|fingerprint| fingerprint == self.config_fingerprint)
            .unwrap_or(false)
    }

    pub fn is_refresh_scope_key(&self, data_id: &str) -> bool {
        REFRESH_SCOPE_DATA_ID == data_id
    }

    /// 本服务配置项的 data_id（如 `adm-rs-svr.toml`），用于把「服务在配置中心里
    /// 不存在」这件事报清楚
    pub fn app_config_data_id(&self) -> &str {
        &self.app_config_data_id
    }

    /// 本服务配置项的**完整定位**（含 namespace / group）。
    ///
    /// 派生「与本服务配置同域」的其它 key 时必须用它，不能用
    /// [`Self::app_config_data_id`] 重新造一个 `ConfigKey::new(None, None, ..)`：
    /// 那样会丢掉 namespace / group，在配了 `dev` / `prod` 分组的环境里写到
    /// **另一个域的根上**，而写入本身不会报错——键就这么凭空少了一层前缀。
    ///
    /// ## 返回值
    /// 已接入配置中心（`[micro-svc]` 里有 `config` 段）时返回完整 key；
    /// 只做注册中心、或本服务 key 不在配置项列表里时返回 `None`
    pub fn app_config_key(&self) -> Option<&ConfigKey> {
        self.config_keys
            .as_ref()?
            .iter()
            .find(|key| key.data_id == self.app_config_data_id)
    }

    /// 是否属于「允许缺失」的配置项
    fn is_optional(&self, data_id: &str) -> bool {
        self.optional_configs.iter().any(|it| it == data_id)
    }

    /// 拉取所有配置项；**单个配置项失败不再丢弃整批**。
    ///
    /// 每个 key 的处置顺序：
    /// 1. 拉到了 → 记快照、放进结果；
    /// 2. 拉不到但有本地快照 → 用快照（后端短时不可用时服务照常起来）；
    /// 3. 是 `refresh-scope.toml` → 自动创建空 key（它本来就是框架自己写的）；
    /// 4. 在 `optional-configs` 里 → 跳过，只打 debug；
    /// 5. 其它 → 记进 `missing`，由调用方决定是启动失败还是仅告警。
    ///
    /// ## 错误
    /// 配置中心客户端不可用时返回 `CfgError::NotInit`（开发机没起 Consul 属正常）。
    pub async fn fetch_configs(&self) -> Result<ConfigFetchOutcome, CfgError> {
        let config_center_client = match self.config.as_ref() {
            Some(client) => client,
            None => {
                return Err(CfgError::NotInit(
                    "no config center client available".to_string(),
                ));
            }
        };

        let mut outcome = ConfigFetchOutcome::default();
        let Some(config_keys) = self.config_keys.as_ref() else {
            return Ok(outcome);
        };
        for config_key in config_keys {
            match config_center_client.fetch(config_key).await {
                Ok(item) => {
                    info!("loaded config: {}", config_key);
                    self.save_snapshot(&item);
                    outcome.items.push(item);
                }
                Err(e) => {
                    if let Some(item) = self.load_snapshot(config_key) {
                        warn!("拉取配置 {} 失败（{:?}），使用本地快照", config_key, e);
                        outcome.items.push(item);
                    } else if self.is_refresh_scope_key(&config_key.data_id) {
                        warn!("refresh-scope key not found in config center, creating it");
                        let item = ConfigItem {
                            key: config_key.clone(),
                            content: String::new(),
                            format: FileFormat::Toml,
                        };
                        if let Err(e) = config_center_client.set_config(config_key, "").await {
                            warn!("failed to create refresh-scope key in config center: {e:?}");
                        }
                        self.save_snapshot(&item);
                        outcome.items.push(item);
                    } else if self.is_optional(&config_key.data_id) {
                        // 可选配置本来就可能不存在，别把启动日志刷成一片告警
                        debug!("可选配置 {} 不存在，跳过: {:?}", config_key, e);
                    } else {
                        warn!("配置中心缺少必需配置项 {}: {:?}", config_key, e);
                        if config_key.data_id == self.app_config_data_id {
                            outcome.app_missing = true;
                        }
                        outcome.missing.push(config_key.data_id.clone());
                    }
                }
            }
        }

        Ok(outcome)
    }

    /// 拉取所有配置项，缺任何一个必需项即失败（全有或全无）。
    ///
    /// ## 错误
    /// 配置中心客户端缺失、或必需项缺失且无快照时返回 `CfgError`。
    pub async fn get_configs(&self) -> Result<Vec<ConfigItem>, CfgError> {
        let outcome = self.fetch_configs().await?;
        if !outcome.missing.is_empty() {
            return Err(CfgError::Init(format!(
                "配置中心缺少必需配置项: {}（确实可以不存在就写进 [micro-svc.consul.config] optional-configs）",
                outcome.missing.join(", ")
            )));
        }
        Ok(outcome.items)
    }

    /// 向配置中心写入（创建或更新）一个配置项。
    ///
    /// 写入后，所有 watch 该 key 的实例会自动感知变更，触发热更新链路。
    ///
    /// ## 错误
    /// 配置中心客户端未初始化或后端写入失败时返回 `CfgError`。
    pub async fn set_config(&self, key: &ConfigKey, content: &str) -> Result<(), CfgError> {
        let config_center_client = self.config.as_ref().ok_or(CfgError::NotInit(
            "config center not configured".to_string(),
        ))?;
        config_center_client
            .set_config(key, content)
            .await
            .map_err(|e| CfgError::Init(e.to_string()))?;
        info!("config key set: {key}");
        Ok(())
    }

    /// 更新 `refresh-scope.toml` 中某一个字段的值。
    ///
    /// 内部先 fetch `refresh-scope.toml` 的当前 TOML 内容，修改指定字段后写回；
    /// 其他字段保持不变。如果 key 不存在则自动创建。写入后自动触发 watch 链路，所有实例热更新。
    ///
    /// ## 参数
    /// - `scope_name`: 作用域名，对应 TOML 字段名（如 `"msg-cache"`）
    /// - `value`: 新值（通常用时间戳）
    ///
    /// ## 错误
    /// config_keys 为空、fetch 失败、TOML 解析失败或写入失败时返回 `CfgError`。
    #[cfg(feature = "config-center")]
    pub async fn set_refresh_scope(&self, scope_name: &str, value: &str) -> Result<(), CfgError> {
        // 从 config_keys 中取任意一个来获取 namespace / group
        let template_key = self
            .config_keys
            .as_ref()
            .and_then(|keys| keys.first())
            .ok_or_else(|| CfgError::NotInit("no config keys available".to_string()))?;

        let data_id = REFRESH_SCOPE_DATA_ID.to_string();

        let scope_key = ConfigKey::new(
            template_key.namespace.clone(),
            template_key.group.clone(),
            data_id.clone(),
        );

        let config_center_client = self.config.as_ref().ok_or(CfgError::NotInit(
            "config center not configured".to_string(),
        ))?;

        // 1. 读取当前内容（不存在则自动创建空 table）
        let current = config_center_client
            .fetch(&scope_key)
            .await
            .unwrap_or_else(|_| ConfigItem {
                key: scope_key.clone(),
                content: String::new(),
                format: FileFormat::Toml,
            });

        // 2. 修改指定字段
        let mut table: toml::Table = if current.content.is_empty() {
            toml::Table::new()
        } else {
            toml::from_str(&current.content).unwrap_or_default()
        };
        table.insert(
            scope_name.to_string(),
            toml::Value::String(value.to_string()),
        );
        let new_content = toml::to_string(&table)
            .map_err(|e| CfgError::Init(format!("toml serialize failed: {e}")))?;

        // 3. 写回
        config_center_client
            .set_config(&scope_key, &new_content)
            .await
            .map_err(|e| CfgError::Init(e.to_string()))?;

        info!("refresh scope updated: {scope_name} = {value}");
        Ok(())
    }

    /// 订阅所有配置项变更，配置变化时调用 `on_change` 回调（含公共配置）。
    ///
    /// ## 错误
    /// 配置中心客户端或配置项列表缺失时返回 `CfgError`。
    pub async fn watch_config_changed<F, Fut>(&self, mut on_change: F) -> Result<(), CfgError>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let config_center_client = self.config.as_ref().ok_or(CfgError::NotInit(
            "config center not configured".to_string(),
        ))?;

        let config_keys = self
            .config_keys
            .as_ref()
            .ok_or(CfgError::NotInit("no config keys available".to_string()))?;

        // 同一客户端只注册一次：配置 reload 完成后会再次调用这里，
        // 若客户端没有重建，旧 watch 仍在运行，重复注册会让 watch 数量翻倍。
        if self.config_watch_registered.swap(true, Ordering::SeqCst) {
            info!("配置变更 watch 已注册，跳过重复注册");
            return Ok(());
        }

        let (config_changed_tx, mut config_changed_rx) = watch::channel(());
        let mut join_handles = Vec::new();
        for config_key in config_keys {
            match config_center_client
                .watch(config_key, config_changed_tx.clone())
                .await
            {
                Ok(Some(join_handle)) => join_handles.push(join_handle),
                Ok(None) => {}
                Err(e) => {
                    // 可选配置挂不上 watch 不算致命：它本来就可能不存在，
                    // 挂不上只是拿不到它的热更新，别连累其它配置项的监听。
                    if self.is_optional(&config_key.data_id) {
                        warn!("可选配置 {} 监听注册失败，跳过: {:?}", config_key, e);
                        continue;
                    }
                    // 注册失败要复位，否则这个客户端之后不会再尝试挂 watch
                    self.config_watch_registered.store(false, Ordering::SeqCst);
                    return Err(CfgError::Init(e.to_string()));
                }
            }
        }

        let join_handle = tokio::spawn(async move {
            info!("watch config changed (including common configs)...");
            loop {
                match config_changed_rx.changed().await {
                    Ok(_) => {
                        let _ = config_changed_rx.borrow().clone();
                        if let Err(e) = on_change().await {
                            warn!("handle config change error: {e:?}");
                        }
                    }
                    Err(err) => {
                        error!("watch config error: {:?}", err);
                        break;
                    }
                }
            }
        });
        join_handles.push(join_handle);

        self.add_join_handles(join_handles);
        Ok(())
    }

    fn snapshot_path(&self, config_key: &ConfigKey) -> Option<PathBuf> {
        self.snapshot_dir
            .clone()
            .map(|dir| dir.join(config_key.to_string()))
    }

    fn save_snapshot(&self, item: &ConfigItem) {
        if let Some(path) = self.snapshot_path(&item.key) {
            let snapshot = ConfigSnapshot {
                format: format!("{:?}", item.format),
                content: item.content.clone(),
            };
            if let Some(parent) = path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    warn!("failed to create snapshot dir: {:?}", e);
                    return;
                }
            }
            match serde_json::to_string(&snapshot) {
                Ok(json) => {
                    if let Err(e) = std::fs::write(&path, json) {
                        warn!("failed to write snapshot: {:?}", e);
                    } else {
                        info!("snapshot saved to {}", path.display());
                    }
                }
                Err(e) => warn!("failed to serialize snapshot: {:?}", e),
            }
        }
    }

    fn load_snapshot(&self, config_key: &ConfigKey) -> Option<ConfigItem> {
        let path = self.snapshot_path(config_key)?;
        let json = std::fs::read_to_string(&path)
            .inspect_err(|e| warn!("failed to read snapshot {}: {:?}", path.display(), e))
            .ok()?;
        let snapshot: ConfigSnapshot = serde_json::from_str(&json)
            .inspect_err(|e| warn!("failed to deserialize snapshot: {:?}", e))
            .ok()?;
        let format = parse_file_format(&snapshot.format)?;
        Some(ConfigItem {
            key: config_key.clone(),
            format,
            content: snapshot.content,
        })
    }

    /// 向注册中心注册当前服务实例。
    ///
    /// 未配置注册中心时为空操作（直接返回 `Ok(())`）。
    ///
    /// ## 错误
    /// 构建服务实例失败或后端注册失败时返回 `RegistryCenterError`。
    pub async fn register(&self) -> Result<(), RegistryCenterError> {
        if let (Some(registry), Some(registry_key)) = (
            self.registry.as_ref().map(Arc::clone),
            self.registry_key.clone(),
        ) {
            let service_instance =
                build_service_instance(registry_key, self.registry_sub_net.clone())?;
            self.service_instance.set(service_instance.clone()).ok();
            registry.register(&service_instance).await?;
        }
        Ok(())
    }

    /// 从注册中心注销当前服务实例。
    ///
    /// 未注册过实例时为空操作（直接返回 `Ok(())`）。
    ///
    /// ## 错误
    /// 后端注销失败时返回 `RegistryCenterError`。
    pub async fn deregister(&self) -> Result<(), RegistryCenterError> {
        if let (Some(registry), Some(service_instance)) = (
            self.registry.as_ref().map(Arc::clone),
            self.service_instance.get().cloned(),
        ) {
            registry.deregister(&service_instance).await?;
        }
        Ok(())
    }

    /// 发现指定服务的健康实例列表。
    ///
    /// `namespace` / `group` 传入 `None` 时使用 HubClient 自身的配置，
    /// 传入 `Some(v)` 时覆盖自身配置。
    ///
    /// ## 错误
    /// 注册中心未配置时返回 `RegistryCenterError::BackendNotEnabled`。
    pub async fn discover(
        &self,
        svc_name: &str,
        namespace: Option<String>,
        group: Option<String>,
    ) -> Result<Vec<ServiceInstance>, RegistryCenterError> {
        let registry = self
            .registry
            .as_ref()
            .ok_or(RegistryCenterError::BackendNotEnabled(
                "registry center not configured".to_string(),
            ))?;
        let effective_namespace =
            namespace.or_else(|| self.registry_key.as_ref().and_then(|k| k.namespace.clone()));
        let effective_group =
            group.or_else(|| self.registry_key.as_ref().and_then(|k| k.group.clone()));
        registry
            .discover(effective_namespace, effective_group, svc_name)
            .await
    }

    /// 列出注册中心里指定 namespace / group 下的全部服务名。
    ///
    /// `namespace` / `group` 传入 `None` 时使用 HubClient 自身的配置，
    /// 传入 `Some(v)` 时覆盖自身配置。不支持枚举的后端返回空列表。
    ///
    /// ## 错误
    /// 注册中心未配置时返回 `RegistryCenterError::BackendNotEnabled`。
    pub async fn list_services(
        &self,
        namespace: Option<String>,
        group: Option<String>,
    ) -> Result<Vec<String>, RegistryCenterError> {
        let registry = self
            .registry
            .as_ref()
            .ok_or(RegistryCenterError::BackendNotEnabled(
                "registry center not configured".to_string(),
            ))?;
        let effective_namespace =
            namespace.or_else(|| self.registry_key.as_ref().and_then(|k| k.namespace.clone()));
        let effective_group =
            group.or_else(|| self.registry_key.as_ref().and_then(|k| k.group.clone()));
        registry
            .list_services(effective_namespace, effective_group)
            .await
    }

    /// 注册中心里使用的服务名；未配置注册中心时为 `None`。
    ///
    /// 供框架内部（如 ID 生成器的 worker node 分配）发现同服务的其它实例。
    pub fn registry_svc_name(&self) -> Option<String> {
        self.registry_key.as_ref().map(|key| key.svc_name.clone())
    }

    /// 是否已接入注册中心。
    pub fn has_registry(&self) -> bool {
        self.registry.is_some() && self.registry_key.is_some()
    }

    fn add_join_handles(&self, handles: Vec<JoinHandle<()>>) {
        self.join_handles.lock().unwrap().extend(handles);
    }
}

fn build_service_instance(
    registry_key: RegistryKey,
    sub_net: Option<IpNet>,
) -> Result<ServiceInstance, RegistryCenterError> {
    let namespace = registry_key.namespace.clone();
    let group = registry_key.group.clone();
    let svc_name = registry_key.svc_name.clone();
    let ip = get_local_ip(sub_net)?;

    // 只有启用 web 的进程才上报监听端口与健康检查 URL；网关、MQ 消费者等
    // 非 axum 进程注册时端口记为 0，不生成健康检查地址。
    #[cfg(feature = "web")]
    let (instance_id, port, health_check_url) = if let Some(port) = get_web_listen_port() {
        let id = get_app_instance_id();
        let health_check_url = get_health_check_url_http_protocol()
            .map(|prefix| format!("{}://{}:{}{}", prefix, ip, port, get_health_check_uri()));
        (id, port, health_check_url)
    } else {
        (get_app_instance_id(), 0u16, None)
    };
    #[cfg(not(feature = "web"))]
    let (instance_id, port, health_check_url) = (get_app_instance_id(), 0u16, None);

    Ok(ServiceInstance {
        namespace,
        group,
        svc_name,
        instance_id,
        ip,
        port,
        health_check_url,
        metadata: build_metadata(),
    })
}

/// 构建注册实例的 metadata。
///
/// 目前只上报 ID 生成器的 worker node，供同服务的其它实例在启动时避让
/// （见 `crate::app::setup_id_worker`）。
fn build_metadata() -> std::collections::HashMap<String, String> {
    let mut metadata = std::collections::HashMap::new();
    #[cfg(feature = "app")]
    if let Some(node) = crate::app::assigned_id_node() {
        metadata.insert(
            crate::app::ID_NODE_METADATA_KEY.to_string(),
            node.to_string(),
        );
    }
    metadata
}

fn parse_file_format(s: &str) -> Option<FileFormat> {
    match s {
        "Toml" => Some(FileFormat::Toml),
        "Json" => Some(FileFormat::Json),
        "Json5" => Some(FileFormat::Json5),
        "Yaml" => Some(FileFormat::Yaml),
        "Ini" => Some(FileFormat::Ini),
        "Ron" => Some(FileFormat::Ron),
        _ => None,
    }
}

/// 后端分支构建出来的组件集合。
///
/// 以前这里是一个 8 元组，加两项就变成 10 元组，调用方解构一次要盯十个名字；
/// 字段化之后新增一项只需要在两个地方各写一遍，读起来也知道各自是什么。
struct BranchConfig {
    config_center_client: Option<Arc<dyn ConfigCenterClient>>,
    registry_center_client: Option<Arc<dyn RegistryCenterClient>>,
    config_keys: Option<Vec<ConfigKey>>,
    /// 允许缺失的配置项（data_id）
    optional_configs: Vec<String>,
    /// 本服务配置项的 data_id，如 `syn-svr.toml`
    app_config_data_id: String,
    snapshot_dir: Option<PathBuf>,
    registry_key: Option<RegistryKey>,
    retry_interval: Duration,
    refresh_interval: Duration,
    ip_net: Option<IpNet>,
}

/// 根据后端配置分支，统一构建 HubClient 所需的各个组件。
///
/// 使用泛型 `C` 统一处理不同后端的客户端类型，避免为 Consul/Etcd/Nacos 各写一套重复逻辑。
///
/// # 参数
/// - `hub_client`: 后端配置中的 HubClient 通用配置（base_url、namespace、group 等）
/// - `micro_svc_config`: 微服务全局配置，用于提取 svc_name、profile 等字段
/// - `config`: 配置中心相关配置（快照目录、文件格式、公共配置列表等）
/// - `client`: 已创建的后端客户端实例，若创建失败则为 `None`
///
/// # 返回
/// 返回 [`BranchConfig`]，含客户端、配置项列表（必需 + 可选）、快照目录、
/// 注册中心 key 与重试/刷新间隔。
fn build_branch<C: ConfigCenterClient + RegistryCenterClient + 'static>(
    hub_client_config: &HubClientConfig,
    micro_svc_config: &MicroSvcConfig,
    config_center_config: &Option<ConfigCenterConfig>,
    registry_center_config: &Option<RegistryCenterConfig>,
    hub_client: Option<C>,
) -> Result<BranchConfig, CfgError> {
    let AppEnv { app_dir, .. } = APP_ENV.get().ok_or(EnvError::GetAppEnv())?;

    // 服务名如果配置为空，在前面传进来的就会是应用名，这里不可能为空
    // 但为了安全起见，仍然使用 ok_or 提供错误信息而非直接 unwrap
    let svc_name = &micro_svc_config
        .svc_name
        .clone()
        .ok_or_else(|| CfgError::NotInit("svc_name is not configured".to_string()))?;
    let profile = &micro_svc_config.profile;
    let namespace = hub_client_config.namespace.clone();
    let group = hub_client_config.group.clone().or_else(|| profile.clone());

    let registry_key = if let Some(_registry_center_config) = registry_center_config {
        Some(RegistryKey {
            namespace: namespace.clone(),
            group: group.clone(),
            svc_name: svc_name.clone(),
        })
    } else {
        None
    };

    let (snapshot_dir, config_keys, optional_configs, app_config_data_id) =
        if let Some(config_center_config) = config_center_config {
            let mut snapshot_dir = config_center_config.snapshot_dir.clone();
            // 如果是相对路径，相对的就是应用目录
            if snapshot_dir.is_relative() {
                snapshot_dir = app_dir.join(snapshot_dir);
            }

            let file_format = config_center_config.file_format.clone();
            // 构建公共配置项的 ConfigKey 列表
            let mut config_keys: Vec<ConfigKey> = config_center_config
                .common_configs
                .iter()
                .map(|data_id| ConfigKey::new(namespace.clone(), group.clone(), data_id.clone()))
                .collect();
            // 可选公共配置与必需项同等对待「拉取与监听」，区别只在缺项时的判定
            for data_id in &config_center_config.optional_configs {
                config_keys.push(ConfigKey::new(
                    namespace.clone(),
                    group.clone(),
                    data_id.clone(),
                ));
            }
            // 添加应用配置项的 ConfigKey
            let app_config_data_id = format!("{}.{}", svc_name, file_format);
            config_keys.push(ConfigKey::new(
                namespace.clone(),
                group.clone(),
                app_config_data_id.clone(),
            ));

            // 刷新作用域 key 也纳入配置中心监听与拉取
            let data_id = REFRESH_SCOPE_DATA_ID.to_string();
            config_keys.push(ConfigKey::new(
                namespace.clone(),
                group.clone(),
                data_id.clone(),
            ));

            (
                Some(snapshot_dir),
                Some(config_keys),
                config_center_config.optional_configs.clone(),
                app_config_data_id,
            )
        } else {
            (None, None, Vec::new(), String::new())
        };

    let hub_client = hub_client.map(Arc::new);
    let config_center_client = hub_client.as_ref().map(|c| {
        let tmp: Arc<dyn ConfigCenterClient> = c.clone();
        tmp
    });
    let registry_center_client = hub_client.as_ref().map(|c| {
        let tmp: Arc<dyn RegistryCenterClient> = c.clone();
        tmp
    });
    let (retry_interval, refresh_interval, ip_net) = registry_center_config
        .as_ref()
        .map(|c| (c.retry_interval, c.refresh_interval, c.sub_net))
        .unwrap_or_default();
    Ok(BranchConfig {
        config_center_client,
        registry_center_client,
        config_keys,
        optional_configs,
        app_config_data_id,
        snapshot_dir,
        registry_key,
        retry_interval,
        refresh_interval,
        ip_net,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::micro_svc::config_center::ConfigCenterError;
    use std::collections::HashMap;

    /// 假后端：内存里存 data_id → content，用来验证「缺项不丢整批」的判定。
    struct FakeClient {
        store: HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl ConfigCenterClient for FakeClient {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn fetch(&self, key: &ConfigKey) -> Result<ConfigItem, ConfigCenterError> {
            match self.store.get(&key.data_id) {
                Some(content) => Ok(ConfigItem {
                    key: key.clone(),
                    format: FileFormat::Toml,
                    content: content.clone(),
                }),
                None => Err(ConfigCenterError::NotFound(key.clone())),
            }
        }

        async fn watch(
            &self,
            _key: &ConfigKey,
            _conifg_changed_sender: watch::Sender<()>,
        ) -> Result<Option<JoinHandle<()>>, ConfigCenterError> {
            Ok(None)
        }

        async fn set_config(
            &self,
            key: &ConfigKey,
            content: &str,
        ) -> Result<(), ConfigCenterError> {
            // 只模拟 refresh-scope 的自建
            assert_eq!(key.data_id, REFRESH_SCOPE_DATA_ID);
            assert!(content.is_empty());
            Ok(())
        }
    }

    fn client(keys: &[&str], optional: &[&str], app: &str, present: &[(&str, &str)]) -> HubClient {
        let store = present
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let namespace = Some("ns".to_string());
        let group = Some("dev".to_string());
        let mut config_keys: Vec<ConfigKey> = keys
            .iter()
            .map(|k| ConfigKey::new(namespace.clone(), group.clone(), k.to_string()))
            .collect();
        for k in optional {
            config_keys.push(ConfigKey::new(
                namespace.clone(),
                group.clone(),
                k.to_string(),
            ));
        }
        config_keys.push(ConfigKey::new(
            namespace.clone(),
            group.clone(),
            app.to_string(),
        ));
        config_keys.push(ConfigKey::new(
            namespace.clone(),
            group.clone(),
            REFRESH_SCOPE_DATA_ID.to_string(),
        ));
        HubClient {
            config: Some(Arc::new(FakeClient { store })),
            config_keys: Some(config_keys),
            optional_configs: optional.iter().map(|k| k.to_string()).collect(),
            app_config_data_id: app.to_string(),
            snapshot_dir: None,
            registry: None,
            registry_key: None,
            registry_sub_net: None,
            service_instance: OnceLock::new(),
            retry_interval: Duration::from_secs(1),
            refresh_interval: Duration::from_secs(1),
            join_handles: Mutex::new(Vec::new()),
            config_watch_registered: AtomicBool::new(false),
            config_fingerprint: String::new(),
        }
    }

    fn data_ids(outcome: &ConfigFetchOutcome) -> Vec<String> {
        outcome
            .items
            .iter()
            .map(|it| it.key.data_id.clone())
            .filter(|id| id != REFRESH_SCOPE_DATA_ID)
            .collect()
    }

    #[tokio::test]
    async fn optional_missing_is_skipped() {
        let hub = client(
            &["redis.toml"],
            &["nats.toml"],
            "svc.toml",
            &[("redis.toml", "url = 1"), ("svc.toml", "svc = 1")],
        );
        let outcome = hub.fetch_configs().await.unwrap();
        assert!(outcome.missing.is_empty(), "可选缺失不应算缺项");
        assert!(!outcome.app_missing);
        assert_eq!(data_ids(&outcome), vec!["redis.toml", "svc.toml"]);
    }

    #[tokio::test]
    async fn required_missing_does_not_drop_others() {
        // nats.toml 缺失、又不在 optional 里：算缺项，但其它配置项照常返回
        // （旧实现会整批丢弃，服务就用本地文件跑了）
        let hub = client(
            &["redis.toml", "nats.toml"],
            &[],
            "svc.toml",
            &[("redis.toml", "url = 1"), ("svc.toml", "svc = 1")],
        );
        let outcome = hub.fetch_configs().await.unwrap();
        assert_eq!(outcome.missing, vec!["nats.toml"]);
        assert!(!outcome.app_missing);
        assert_eq!(data_ids(&outcome), vec!["redis.toml", "svc.toml"]);
        // 全有或全无语义仍然保留
        assert!(hub.get_configs().await.is_err());
    }

    #[tokio::test]
    async fn missing_app_config_is_flagged() {
        let hub = client(
            &["redis.toml"],
            &[],
            "svc.toml",
            &[("redis.toml", "url = 1")],
        );
        let outcome = hub.fetch_configs().await.unwrap();
        assert!(outcome.app_missing, "本服务配置项缺失必须单独标出来");
        assert_eq!(outcome.missing, vec!["svc.toml"]);
    }
}
