use std::fs::File;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use galax_discovery::ServiceInstance;

/// 服务发现多源配置枚举。支持 Static 本地发现和 Nacos 动态发现。
///
/// 注意:此处的「服务发现」指的是从注册中心拉取「某个服务名下的物理实例列表」,
/// 与 [`DynamicConfigSpec`] 所描述的「动态配置源(路由/插件/服务策略)」是两回事,
/// 二者可以独立配置、分别对接不同的后端。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DiscoveryConfig {
    /// 静态服务实例发现
    Static {
        /// 静态服务注册映射，键为服务名，值为该服务下的物理节点实例列表
        services: std::collections::HashMap<String, Vec<ServiceInstance>>,
    },
    /// Nacos 服务发现
    Nacos {
        /// Nacos 服务器地址，例如 "http://127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID，可选
        namespace: Option<String>,
        /// 监听组名称，可选，默认 DEFAULT_GROUP
        group: Option<String>,
        /// 认证用户名，可选
        username: Option<String>,
        /// 认证密码，可选
        password: Option<String>,
    },
}

/// 动态配置源的静态描述:告诉网关「去哪里拉动态配置」。
///
/// 网关启动时根据此字段选择并构造对应的 [`ConfigSource`](crate::source::ConfigSource) 实现。
/// 支持本地文件(`File`)与 Nacos 配置中心(`Nacos`)两种分支,
/// 由 `DynamicConfigSpec::build`(实现见 [`source`](crate::source) 模块)内部转译为具体实现;
/// 后续可平滑扩展 `Etcd` 等。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DynamicConfigSpec {
    /// 基于本地单文件的配置源。整份 YAML 直接对应 [`crate::dynamic::DynamicConfig`],
    /// 修改保存后网关会在 300ms 内自动热重载。
    File {
        /// 完整配置 YAML 的物理路径
        path: String,
    },
    /// 基于 Nacos 配置中心的动态配置源。一个 `data_id` 对应一份完整
    /// [`DynamicConfig`] YAML 字符串,在 Nacos 控制台修改后经长连接实时推送热重载。
    Nacos {
        /// Nacos 服务器地址,例如 "127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选;"" 或 None 代表 public 命名空间
        namespace: Option<String>,
        /// 配置分组,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 配置 dataId,例如 "gateway-dynamic.yaml"
        data_id: String,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<String>,
    },
}

/// 网关启动配置。
///
/// 遵循「静态-动态」分层原则:此处只保留启动必需的、变更频率极低的字段;
/// 与业务规则相关的路由、全局插件、服务级策略等已迁移至动态配置源
/// (参见 [`crate::dynamic::DynamicConfig`]),支持运行期热更新。
#[derive(Debug, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// 网关监听的本地端口，例如 8000
    pub port: u16,

    /// 服务发现多源配置列表(为空则不启用服务发现,直连模式)
    #[serde(default)]
    pub discovery: Vec<DiscoveryConfig>,

    /// 是否开启「服务发现衍生的兜底路由」自动同步,默认 false。
    ///
    /// 该开关与动态配置源相互独立:即使 `dynamic_config` 已经承担了路由的动态化,
    /// 仍可通过打开此开关,让服务发现新增的服务自动获得一条 `/<service>/**` 兜底路由,
    /// 避免每接入一个新服务都要手动写路由 YAML。
    #[serde(default)]
    pub dynamic_route: bool,

    /// 动态配置源规格
    pub dynamic_config: DynamicConfigSpec,

    /// Pingora 原生服务器配置(可选),可以直接序列化并透明赋给 Pingora Server
    pub pingora: Option<pingora::server::configuration::ServerConf>,
}

impl GatewayConfig {
    /// 配合 Pingora 命令行参数 Opt，尝试从其指定的路径加载配置文件。
    /// 如果 Opt 中未指定 conf 路径，则默认加载当前目录下的 "gateway.yaml" 兜底。
    pub fn load_from_opt(opt: &pingora::server::configuration::Opt) -> anyhow::Result<Self> {
        let config_path = opt.conf.as_deref().unwrap_or("gateway.yaml");
        log::info!("正在加载网关启动配置文件: {}", config_path);

        let file = File::open(config_path)
            .with_context(|| format!("打开配置文件 {} 失败", config_path))?;
        let config: Self = serde_yaml::from_reader(file)
            .with_context(|| format!("解析配置文件 {} 失败", config_path))?;
        config
            .validate()
            .with_context(|| format!("配置文件 {} 语义校验失败", config_path))?;

        Ok(config)
    }

    /// 校验静态启动配置语义。在 [`load_from_opt`](Self::load_from_opt) 反序列化后调用,
    /// 实现"启动即暴露问题",避免运行时才因非法配置失败。
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.port == 0 {
            anyhow::bail!("网关监听端口 port 不能为 0");
        }
        match &self.dynamic_config {
            DynamicConfigSpec::File { path } => {
                if path.trim().is_empty() {
                    anyhow::bail!("动态配置源 File 的 path 不能为空");
                }
            }
            DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => {
                if server_addr.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 server_addr 不能为空");
                }
                if data_id.trim().is_empty() {
                    anyhow::bail!("动态配置源 Nacos 的 data_id 不能为空");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_port(port: u16) -> GatewayConfig {
        GatewayConfig {
            port,
            discovery: vec![],
            dynamic_route: false,
            dynamic_config: DynamicConfigSpec::File { path: "x.yaml".to_string() },
            pingora: None,
        }
    }

    #[test]
    fn test_validate_rejects_zero_port() {
        let cfg = cfg_with_port(0);
        let err = cfg.validate().expect_err("port=0 应校验失败");
        assert!(
            format!("{:?}", err).contains("port"),
            "错误信息应提示 port,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_accepts_nonzero_port() {
        let cfg = cfg_with_port(8000);
        assert!(cfg.validate().is_ok(), "非零端口应通过校验");
    }

    #[test]
    fn test_validate_rejects_empty_file_path() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::File { path: "   ".to_string() };
        let err = cfg.validate().expect_err("空 path 应校验失败");
        assert!(
            format!("{:?}", err).contains("path"),
            "错误信息应提示 path,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_nacos_server_addr() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: "".to_string(),
            namespace: None,
            group: None,
            data_id: "gateway.yaml".to_string(),
            username: None,
            password: None,
        };
        let err = cfg.validate().expect_err("空 server_addr 应校验失败");
        assert!(
            format!("{:?}", err).contains("server_addr"),
            "错误信息应提示 server_addr,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_nacos_data_id() {
        let mut cfg = cfg_with_port(8000);
        cfg.dynamic_config = DynamicConfigSpec::Nacos {
            server_addr: "127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            data_id: "  ".to_string(),
            username: None,
            password: None,
        };
        let err = cfg.validate().expect_err("空 data_id 应校验失败");
        assert!(
            format!("{:?}", err).contains("data_id"),
            "错误信息应提示 data_id,实际:{}",
            err
        );
    }
}
