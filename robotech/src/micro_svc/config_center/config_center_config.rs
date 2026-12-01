use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use wheel_rs::serde::{path_buf_serde, vec_serde};

/// 配置中心的本地配置：配置文件格式、公共配置列表与本地快照目录。
///
/// `common_configs` 是需要加载的公共配置项列表；`optional_configs` 是「有就用、
/// 没有也不算错」的公共配置项；`snapshot_dir` 为本地快照目录，当后端拉取失败时
/// 用于回退到最近一次成功获取的配置。
///
/// ## 为什么要有 `optional_configs`
///
/// 配置中心里的一份 key 属于「共享基础设施」，不是每个服务都用得上：只用 Redis
/// 的服务没必要逼着运维在 KV 里建一份 `nats.toml`。但**必需项缺失必须炸**——
/// 否则服务会拿着镜像里的本地配置静默跑起来，行为和配置中心里写的完全不是一回事，
/// 比启动失败难查得多。两者的分界线就是这张表：列进 `common_configs` 的缺一个就
/// 启动失败，列进 `optional_configs` 的缺了就跳过。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ConfigCenterConfig {
    /// 配置文件格式
    #[serde(default = "file_format_default")]
    pub file_format: String,
    /// 公共配置（必需）：列出来的 key 必须真实存在，缺一个就启动失败
    #[serde(with = "vec_serde", default)]
    pub common_configs: Vec<String>,
    /// 可选公共配置：拉不到就跳过，不报错、也不影响其它配置项
    #[serde(with = "vec_serde", default)]
    pub optional_configs: Vec<String>,
    /// 本地快照目录
    #[serde(with = "path_buf_serde", default = "snapshot_dir_default")]
    pub snapshot_dir: PathBuf,
}

fn file_format_default() -> String {
    "toml".to_string()
}

fn snapshot_dir_default() -> PathBuf {
    PathBuf::from("snapshot")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_configs_default_empty() {
        let cfg: ConfigCenterConfig = toml::from_str("file-format = \"toml\"").unwrap();
        assert!(cfg.common_configs.is_empty());
        assert!(cfg.optional_configs.is_empty());
    }

    #[test]
    fn optional_configs_parsed() {
        let cfg: ConfigCenterConfig = toml::from_str(
            "common-configs = [\"redis.toml\"]\noptional-configs = [\"nats.toml\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.common_configs, vec!["redis.toml"]);
        assert_eq!(cfg.optional_configs, vec!["nats.toml"]);
    }
}
