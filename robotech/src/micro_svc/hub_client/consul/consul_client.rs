//! Consul 后端适配器。
//!
//! Consul 的 KV 是语言无关的标准 HTTP API，这里直接拼 `/v1/kv/...` 调用，不依赖
//! 任何 Consul 专用 SDK。变更感知用 Consul 的 blocking query 机制：带着上一次拿到的
//! `ModifyIndex` 去发起下一次请求，Consul agent 会一直 hold 住连接，直到该 key 有
//! 变化或超时才返回——本质是长轮询，不是真正的服务端推送，所以watch的实时性弱于
//! etcd/Nacos，但胜在协议极其简单、不需要额外依赖。
use crate::micro_svc::config_center::{
    ConfigCenterClient, ConfigCenterError, ConfigItem, ConfigKey,
};
use crate::micro_svc::hub_client_config::HubClientConfig;
use crate::micro_svc::{
    HubClientError, MicroSvcConfig, RegistryCenterClient, RegistryCenterError, ServiceInstance,
};
use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;

/// Consul 后端客户端：同时实现配置中心（KV）与注册中心（Agent / Health）能力。
///
/// 通过标准 HTTP API 与 Consul 通信，不依赖专用 SDK。
pub struct ConsulClient {
    reqwest_client: reqwest::Client,
    base_url: String,
    blocking_query_timeout: Duration,
}

#[derive(Deserialize)]
struct ConsulKvEntry {
    /// Consul 返回的值(base64 编码，需要解码后才能使用)
    #[serde(rename = "Value")]
    value: Option<String>,
    /// Consul 返回的修改索引，用于 next request 的 blocking query
    #[serde(rename = "ModifyIndex")]
    modify_index: u64,
}

impl ConsulClient {
    const CLIENT_NAME: &'static str = "consul";

    /// 根据微服务配置创建 Consul 客户端。
    ///
    /// 取 `consul.hub_client.base_url` 的第一个地址（去掉末尾 `/`）作为基础 URL。
    ///
    /// ## Panics
    /// 调用方需保证 `micro_svc_config.consul` 为 `Some`（`HubClient::new` 内部会先判断），
    /// 否则此处 `unwrap` 会 panic。
    pub fn new(micro_svc_config: MicroSvcConfig) -> Result<Self, HubClientError> {
        let MicroSvcConfig {
            consul: consul_config,
            ..
        } = micro_svc_config;
        let consul_config = consul_config.unwrap(); // 调用new方法前判断consul_config必须为Some
        let HubClientConfig { base_url, .. } = consul_config.hub_client.clone();
        let base_url = base_url[0].trim_end_matches('/').to_string();
        let blocking_query_timeout = consul_config.blocking_query_timeout;
        Ok(Self {
            reqwest_client: reqwest::Client::new(),
            base_url,
            blocking_query_timeout,
        })
    }

    /// 获取 Consul 中指定 key 的值
    /// 正常查询（不带 index 参数），Consul 会立即返回当前值 + 一个 X-Consul-Index 响应头（也叫 ModifyIndex）
    /// 阻塞查询（带 index + wait）, Consul 收到这个请求后会：
    /// 1. 对比当前 key 的 ModifyIndex 是否已经大于 index 参数的值
    /// 2. 如果已变化 → 立即返回新值
    /// 3. 如果没变化 → hold 住 HTTP 连接，最长等待 wait 参数的值（即 blocking_query_timeout）
    /// 4. 期间 key 一旦变化就立即返回
    /// 5. 如果超时了还没变 → 返回和之前相同的响应
    async fn fetch_kv_raw(
        reqwest_client: &reqwest::Client,
        base_url: &str,
        key: &str,
        last_index: &Option<String>,
        blocking_query_timeout: &Duration,
    ) -> Result<Option<ConsulKvEntry>, ConfigCenterError> {
        let mut url = format!("{}/v1/kv/{}", base_url, key);
        if let Some(idx) = last_index {
            url = format!(
                "{url}?index={idx}&wait={}s",
                blocking_query_timeout.as_secs()
            );
        }
        let resp = reqwest_client
            .get(&url)
            .send()
            .await
            .map_err(|e| ConfigCenterError::Connection(e.to_string()))?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let entries: Vec<ConsulKvEntry> = resp
            .json()
            .await
            .map_err(|e| ConfigCenterError::Parse(e.to_string()))?;
        Ok(entries.into_iter().next())
    }
}

/// Consul 返回的值是 base64 编码，需要解码后才能使用
fn decode_value(raw: &str) -> Result<String, ConfigCenterError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|e| ConfigCenterError::Parse(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| ConfigCenterError::Parse(e.to_string()))
}

fn build_svc_name(service_instance: ServiceInstance) -> String {
    let namespace = if let Some(namespace) = &service_instance.namespace {
        format!("{}-", namespace)
    } else {
        "".to_string()
    };
    let group = if let Some(group) = &service_instance.group {
        format!("{}-", group)
    } else {
        "".to_string()
    };
    format!("{}{}{}", namespace, group, service_instance.svc_name)
}

#[async_trait]
impl ConfigCenterClient for ConsulClient {
    fn name(&self) -> &'static str {
        Self::CLIENT_NAME
    }

    async fn fetch(&self, config_key: &ConfigKey) -> Result<ConfigItem, ConfigCenterError> {
        let consul_key = config_key.to_string();
        let entry = Self::fetch_kv_raw(
            &self.reqwest_client,
            &self.base_url,
            &consul_key,
            &None,
            &self.blocking_query_timeout,
        )
        .await
        .map_err(|e| ConfigCenterError::Connection(e.to_string()))?
        .ok_or(ConfigCenterError::NotFound(config_key.clone()))?;

        let raw = entry
            .value
            .ok_or(ConfigCenterError::NotFound(config_key.clone()))?;
        let content = decode_value(&raw).map_err(|e| ConfigCenterError::Parse(e.to_string()))?;
        Ok(ConfigItem {
            key: config_key.clone(),
            format: config_key
                .infer_file_format()
                .ok_or(ConfigCenterError::UnknownFileFormat(consul_key.to_string()))?,
            content,
        })
    }

    async fn watch(
        &self,
        config_key: &ConfigKey,
        config_changed_sender: watch::Sender<()>,
    ) -> Result<Option<JoinHandle<()>>, ConfigCenterError> {
        let reqwest_client = self.reqwest_client.clone();
        let base_url = self.base_url.to_string();
        let config_key = config_key.to_string();
        let blocking_query_timeout = self.blocking_query_timeout;

        let join_handle = tokio::spawn(async move {
            // 上一次拿到的 ModifyIndex；为 None 表示 key 当前不存在
            let mut last_index: Option<String> = None;
            // key 当前是否处于「不存在」状态
            let mut missing = false;
            // 是否已经建立过基线：首次成功读取只记录 index，不触发 reload
            let mut initialized = false;
            let mut error_logged = false;

            loop {
                match Self::fetch_kv_raw(
                    &reqwest_client,
                    &base_url,
                    &config_key,
                    &last_index,
                    &blocking_query_timeout,
                )
                .await
                {
                    Ok(Some(entry)) => {
                        error_logged = false;

                        let new_index = entry.modify_index.to_string();
                        let changed_by_index = last_index
                            .as_ref()
                            .map(|last| *last != new_index)
                            .unwrap_or(false);
                        // 从「不存在」变为「存在」也是一次真实变更
                        let appeared = missing;

                        missing = false;
                        last_index = Some(new_index);

                        let should_notify = initialized && (changed_by_index || appeared);
                        initialized = true;

                        if should_notify && config_changed_sender.send(()).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        error_logged = false;

                        // key 不存在：可能是从未创建，也可能是被删除。
                        // 只有「从存在变为删除」才需要通知一次（上层会回退到文件配置）；
                        // 一直不存在时不能反复触发，否则会变成每 3 秒一次全量 reload。
                        if last_index.is_some() && !missing {
                            last_index = None;
                            missing = true;
                            if config_changed_sender.send(()).is_err() {
                                return;
                            }
                        } else {
                            missing = true;
                        }

                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                    Err(e) => {
                        if !error_logged {
                            warn!("consul watch 请求失败({config_key}): {e:?}，将持续重试");
                            error_logged = true;
                        }
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                }
            }
        });

        Ok(Some(join_handle))
    }

    async fn set_config(&self, key: &ConfigKey, content: &str) -> Result<(), ConfigCenterError> {
        let consul_key = key.to_string();
        let url = format!("{}/v1/kv/{}", self.base_url, consul_key);
        let response = self
            .reqwest_client
            .put(&url)
            .body(content.to_string())
            .send()
            .await
            .map_err(|e| ConfigCenterError::Connection(e.to_string()))?;

        // 非 2xx 必须当失败：ACL 拒绝是 403、key 含非法字符是 400，
        // 但请求本身发得出去。只看「有没有传输错误」会把「写被拒」报成成功，
        // 调用方（例如网关回执）就以为提交过了。
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ConfigCenterError::Internal(format!(
                "写入 {consul_key} 被拒绝：HTTP {status}，响应：{}",
                truncate_body(&body)
            )));
        }
        // Consul 的 KV PUT 正常返回 200 + `true`；带 cas 且比较失败时返回
        // `false`——那是「没写进去」，不是成功。
        let body = response
            .text()
            .await
            .map_err(|e| ConfigCenterError::Connection(e.to_string()))?;
        if body.trim() != "true" {
            return Err(ConfigCenterError::Internal(format!(
                "写入 {consul_key} 未生效：响应体为 {}",
                truncate_body(&body)
            )));
        }
        Ok(())
    }
}

/// 按 `discover` 相同的前缀规则过滤服务名并排序去重。
///
/// `discover` 用 `{namespace}-{group}-{svc_name}` 作为注册名；这里反向用
/// `{namespace}-{group}-` 作为前缀，保留命中的名字并剥离前缀得到裸 `svc_name`。
/// namespace / group 为 `None` 时对应前缀段为空；两者皆为 `None` 时前缀为空，
/// 即列出全部服务名。抽成纯函数便于不依赖网络做单测。
fn filter_service_names(
    names: impl IntoIterator<Item = String>,
    namespace: Option<&str>,
    group: Option<&str>,
) -> Vec<String> {
    let ns_prefix = namespace.map(|n| format!("{}-", n)).unwrap_or_default();
    let group_prefix = group.map(|g| format!("{}-", g)).unwrap_or_default();
    let prefix = format!("{}{}", ns_prefix, group_prefix);
    let unique: BTreeSet<String> = names
        .into_iter()
        .filter_map(|name| name.strip_prefix(&prefix).map(|s| s.to_string()))
        .collect();
    unique.into_iter().collect()
}

#[cfg(feature = "micro-svc-client")]
#[async_trait]
impl RegistryCenterClient for ConsulClient {
    fn name(&self) -> &'static str {
        Self::CLIENT_NAME
    }

    async fn register(
        &self,
        service_instance: &ServiceInstance,
    ) -> Result<(), RegistryCenterError> {
        let url = format!("{}/v1/agent/service/register", self.base_url);
        let svc_name = build_svc_name(service_instance.clone());
        let body = serde_json::json!({
            "ID": service_instance.instance_id,
            "Name": svc_name,
            "Address": service_instance.ip,
            "Port": service_instance.port,
            "Meta": service_instance.metadata,
            "Check": service_instance.health_check_url.as_ref().map(|url| {
                serde_json::json!({
                    "HTTP": url,
                    "Interval": "10s",
                    "DeregisterCriticalServiceAfter": "30s"
                })
            }),
        });
        self.reqwest_client
            .put(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| RegistryCenterError::Connection(e.to_string()))?;
        Ok(())
    }

    async fn deregister(
        &self,
        service_instance: &ServiceInstance,
    ) -> Result<(), RegistryCenterError> {
        let url = format!(
            "{}/v1/agent/service/deregister/{}",
            self.base_url, service_instance.instance_id
        );
        self.reqwest_client
            .put(&url)
            .send()
            .await
            .map_err(|e| RegistryCenterError::Connection(e.to_string()))?;
        Ok(())
    }

    async fn discover(
        &self,
        namespace: Option<String>,
        group: Option<String>,
        svc_name: &str,
    ) -> Result<Vec<ServiceInstance>, RegistryCenterError> {
        #[derive(Deserialize)]
        struct ConsulHealthEntry {
            #[serde(rename = "Service")]
            service: ConsulServiceEntry,
        }

        #[derive(Deserialize)]
        struct ConsulServiceEntry {
            #[serde(rename = "ID")]
            id: String,
            #[serde(rename = "Service")]
            service: String,
            #[serde(rename = "Address")]
            address: String,
            #[serde(rename = "Port")]
            port: u16,
            #[serde(default, rename = "Meta")]
            meta: HashMap<String, String>,
        }

        let ns_prefix = namespace
            .as_ref()
            .map(|n| format!("{}-", n))
            .unwrap_or_default();
        let group_prefix = group
            .as_ref()
            .map(|g| format!("{}-", g))
            .unwrap_or_default();
        let full_svc_name = format!("{}{}{}", ns_prefix, group_prefix, svc_name);

        let url = format!(
            "{}/v1/health/service/{}?passing=true",
            self.base_url, full_svc_name
        );
        let resp = self
            .reqwest_client
            .get(&url)
            .send()
            .await
            .map_err(|e| RegistryCenterError::Connection(e.to_string()))?;
        let entries: Vec<ConsulHealthEntry> = resp
            .json()
            .await
            .map_err(|e| RegistryCenterError::Parse(e.to_string()))?;
        Ok(entries
            .into_iter()
            .map(|entry| ServiceInstance {
                namespace: namespace.clone(),
                group: group.clone(),
                instance_id: entry.service.id,
                svc_name: entry.service.service,
                ip: entry.service.address,
                port: entry.service.port,
                metadata: entry.service.meta,
                health_check_url: None,
            })
            .collect())
    }

    /// 列出注册中心里指定 namespace / group 下的全部服务名。
    ///
    /// Consul 的 `/v1/catalog/services` 返回一个 JSON object：key 即注册时用的服务名，
    /// value 为 tag 数组（这里只取 key）。过滤规则与 `discover` 一致，见
    /// [`filter_service_names`]。HTTP 失败与响应解析失败映射到已有的
    /// `RegistryCenterError::Connection` / `RegistryCenterError::Parse`，不新增错误类型。
    async fn list_services(
        &self,
        namespace: Option<String>,
        group: Option<String>,
    ) -> Result<Vec<String>, RegistryCenterError> {
        let url = format!("{}/v1/catalog/services", self.base_url);
        let resp = self
            .reqwest_client
            .get(&url)
            .send()
            .await
            .map_err(|e| RegistryCenterError::Connection(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(RegistryCenterError::Connection(format!(
                "GET /v1/catalog/services returned {}",
                resp.status()
            )));
        }
        // object 的 value（tag 数组）用不到，只关心 key；用 HashMap 让重复 key 在
        // 反序列化阶段即被合并，再交给纯函数做前缀过滤与排序去重。
        let catalog: HashMap<String, Vec<String>> = resp
            .json()
            .await
            .map_err(|e| RegistryCenterError::Parse(e.to_string()))?;
        Ok(filter_service_names(
            catalog.into_keys(),
            namespace.as_deref(),
            group.as_deref(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// /v1/catalog/services 的响应是一个 JSON object：key 是服务名，value 是 tag 数组。
    /// 解析出的 key 应被排序去重（额外混入重复项验证去重）。
    #[test]
    fn parse_json_object_extracts_sorted_unique_names() {
        let body = r#"{
            "svc-b": ["tag"],
            "svc-a": ["prod", "v1"],
            "svc-c": []
        }"#;
        let catalog: HashMap<String, Vec<String>> = serde_json::from_str(body).unwrap();
        // 故意再混入一个重复名字，验证纯函数会去重
        let names = catalog.into_keys().chain(["svc-a".to_string()]);
        assert_eq!(
            filter_service_names(names, None, None),
            vec![
                "svc-a".to_string(),
                "svc-b".to_string(),
                "svc-c".to_string()
            ]
        );
    }

    /// 前缀规则与 discover 一致：{namespace}-{group}-{svc_name}。
    #[test]
    fn filter_service_names_by_namespace_and_group_prefix() {
        let names = vec![
            "prod-pay-order-svc".to_string(),
            "prod-pay-user-svc".to_string(),
            "prod-ship-order-svc".to_string(),
            "dev-pay-order-svc".to_string(),
            "standalone-svc".to_string(),
            "prod-pay-order-svc".to_string(), // 重复
        ];
        // namespace=prod + group=pay → 前缀 "prod-pay-"，剥离后得到裸 svc_name
        assert_eq!(
            filter_service_names(names.clone(), Some("prod"), Some("pay")),
            vec!["order-svc".to_string(), "user-svc".to_string()]
        );
        // 仅 namespace=prod → 前缀 "prod-"
        assert_eq!(
            filter_service_names(names.clone(), Some("prod"), None),
            vec![
                "pay-order-svc".to_string(),
                "pay-user-svc".to_string(),
                "ship-order-svc".to_string(),
            ]
        );
        // 两者皆 None → 前缀为空，列出全部（名字原样保留），排序去重
        assert_eq!(
            filter_service_names(names, None, None),
            vec![
                "dev-pay-order-svc".to_string(),
                "prod-pay-order-svc".to_string(),
                "prod-pay-user-svc".to_string(),
                "prod-ship-order-svc".to_string(),
                "standalone-svc".to_string(),
            ]
        );
    }
}

/// 把后端响应体裁到能进日志的长度。
///
/// Consul 的错误响应通常很短（`ACL not found`、`Invalid key`），但成功响应或
/// 代理返回的 HTML 错误页可能很长；原样塞进错误信息会把日志冲掉。
fn truncate_body(body: &str) -> String {
    /// 够看清是哪类错误，又不会占满一行日志
    const MAX: usize = 200;
    let trimmed = body.trim();
    if trimmed.chars().count() <= MAX {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(MAX).collect();
    format!("{head}…")
}
