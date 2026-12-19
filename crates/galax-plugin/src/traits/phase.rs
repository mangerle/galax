//! 插件生命周期阶段与错误策略定义。

/// 插件生命周期阶段。
///
/// 与 [`PluginPhases`] 位掩码一一对应：`PluginPhase::bit()` 是唯一的阶段到阶段位映射，
/// 位掩码常量均由该方法派生，避免两套阶段表达在命名与位定义上再次漂移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginPhase {
    RequestFilter,
    RequestBodyFilter,
    UpstreamPeerFilter,
    ResponseFilter,
    ResponseBodyFilter,
    OnProxyError,
    Logging,
}

impl PluginPhase {
    /// 全部阶段，按生命周期顺序排列。
    pub const ALL: [Self; 7] = [
        Self::RequestFilter,
        Self::UpstreamPeerFilter,
        Self::RequestBodyFilter,
        Self::ResponseFilter,
        Self::ResponseBodyFilter,
        Self::OnProxyError,
        Self::Logging,
    ];

    /// 返回该阶段对应的阶段位标志（阶段到掩码的唯一映射）。
    pub const fn bit(self) -> PluginPhases {
        PluginPhases(match self {
            Self::RequestFilter => 1 << 0,
            Self::UpstreamPeerFilter => 1 << 1,
            Self::RequestBodyFilter => 1 << 2,
            Self::ResponseFilter => 1 << 3,
            Self::ResponseBodyFilter => 1 << 4,
            Self::OnProxyError => 1 << 5,
            Self::Logging => 1 << 6,
        })
    }

    /// 返回该阶段默认错误策略。
    pub const fn default_error_policy(self) -> PluginErrorPolicy {
        match self {
            Self::RequestFilter
            | Self::RequestBodyFilter
            | Self::UpstreamPeerFilter
            | Self::ResponseFilter => PluginErrorPolicy::FailClosed,
            Self::ResponseBodyFilter | Self::OnProxyError | Self::Logging => {
                PluginErrorPolicy::FailOpen
            }
        }
    }
}

/// 插件钩子执行失败时的网关策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginErrorPolicy {
    /// 终止当前请求或响应流，防止安全或数据转换插件失效后继续放行。
    FailClosed,
    /// 记录并跳过错失插件，优先保持主链路可用。
    FailOpen,
}

impl PluginErrorPolicy {
    /// 是否必须终止当前阶段。
    pub const fn should_abort(self) -> bool {
        matches!(self, Self::FailClosed)
    }
}

/// 插件参与的 Pingora 代理生命周期阶段位掩码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginPhases(u8);

impl PluginPhases {
    pub const EMPTY: Self = Self(0);
    pub const REQUEST_FILTER: Self = PluginPhase::RequestFilter.bit();
    pub const UPSTREAM_PEER_FILTER: Self = PluginPhase::UpstreamPeerFilter.bit();
    pub const REQUEST_BODY_FILTER: Self = PluginPhase::RequestBodyFilter.bit();
    pub const RESPONSE_FILTER: Self = PluginPhase::ResponseFilter.bit();
    pub const RESPONSE_BODY_FILTER: Self = PluginPhase::ResponseBodyFilter.bit();
    pub const ON_PROXY_ERROR: Self = PluginPhase::OnProxyError.bit();
    pub const LOGGING: Self = PluginPhase::Logging.bit();
    pub const ALL: Self = Self(0b0111_1111);

    /// 判断当前位掩码是否包含指定阶段标志。
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 判断当前位掩码是否包含指定生命周期阶段。
    pub const fn contains_phase(self, phase: PluginPhase) -> bool {
        self.contains(phase.bit())
    }

    /// 合并两个阶段位掩码。
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl std::ops::BitOr for PluginPhases {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}
