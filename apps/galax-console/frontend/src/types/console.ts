import type { RouteDefinitionDto, RouteTimeoutConfig } from '../utils/routeCodec.ts';

/** 插件视图项（与后端 build_plugin_view_list 返回结构对齐） */
export interface PluginViewItem {
  name: string;
  title: string;
  description: string;
  category: string;
  builtIn: boolean;
  enabled: boolean;
  priority: number;
  configYaml: string;
}

/** 插件配置保存载荷 */
export interface PluginConfigPayload {
  enabled: boolean;
  configYaml: string;
  priority: number;
}

/** 轻量服务名称条目 */
export interface ServiceNameItem {
  name: string;
  serviceType: string;
}

/** 服务实例展示数据 */
export interface ServiceInstanceSummary {
  ip: string;
  port: number;
  weight: number;
  healthy: boolean;
  protocol: string;
  metadata: Record<string, string>;
}

/** 服务健康检查配置 */
export interface HealthCheckConfig {
  type: 'tcp' | 'http' | 'https';
  path?: string;
  interval_secs: number;
  timeout_ms: number;
  consecutive_success: number;
  consecutive_failure: number;
  parallel: boolean;
}

/** 上游重试与弹性策略配置（路由级与服务级共用） */
export interface RetryConfig {
  enabled?: boolean | null;
  max_retries?: number | null;
  methods?: string[] | null;
  on_connect?: boolean | null;
  on_timeout?: boolean | null;
  on_status?: number[] | null;
  on_grpc_status?: number[] | null;
  backoff_ms?: number | null;
  max_backoff_ms?: number | null;
  total_budget_ms?: number | null;
}

/** 上游 TLS / mTLS 双向认证配置（Galax -> 上游服务端） */
export interface UpstreamTlsConfig {
  client_cert?: string | null;
  client_key?: string | null;
  ca_cert?: string | null;
  verify_cert?: boolean;
  verify_hostname?: boolean;
}

/** 服务聚合展示数据 */
export interface ServiceSummary {
  name: string;
  port: number;
  namespace: string;
  serviceType: string;
  endpoints: string[];
  instances: ServiceInstanceSummary[];
  lb_policy?: string;
  protocol?: string;
  tls?: boolean;
  health_check?: HealthCheckConfig | null;
  timeout?: RouteTimeoutConfig | null;
  retry?: RetryConfig | null;
  upstream_tls?: UpstreamTlsConfig | null;
}

/** 服务级配置更新载荷 */
export interface ServiceConfigPayload {
  lb_policy: string;
  protocol: string;
  tls: boolean;
  health_check: HealthCheckConfig | null;
  timeout: RouteTimeoutConfig | null;
  retry?: RetryConfig | null;
  upstream_tls?: UpstreamTlsConfig | null;
}

/** 服务发现源类型 */
export type DiscoverySourceType = 'Static' | 'Nacos' | 'Eureka' | 'Dns' | 'Kubernetes';

/** 服务发现源展示数据 */
export interface DiscoverySourceSummary {
  id: string;
  type: DiscoverySourceType;
  enabled: boolean;
  active: boolean;
  config: Record<string, unknown>;
}

/** 下游客户端 mTLS 校验模式 */
export type ClientAuthMode = 'none' | 'optional' | 'required';

/** 域名级下游客户端 mTLS 双向认证配置 */
export interface DomainClientAuthConfig {
  mode: ClientAuthMode;
  ca_cert?: string | null;
  verify_depth?: number | null;
  forward_headers?: boolean;
}

/** 域名配置 */
export interface DomainConfig {
  host: string;
  https_mode: 'off' | 'on' | 'force';
  certificate_id: string | null;
  client_auth?: DomainClientAuthConfig | null;
}

/** 证书摘要 */
export interface CertificateSummary {
  id: string;
  cert: string;
  domains: string[];
  validityStart: string;
  validityEnd: string;
}

/** OpenAPI 来源 */
export type OpenapiLocation =
  | { type: 'local'; path: string }
  | { type: 'remote'; url: string; refresh_interval?: number }
  | { type: 'inline'; content: string };

/** MCP 工具级 RBAC 规则 */
export interface McpToolRbacRule {
  tool_pattern: string;
  allowed_roles: string[];
}

/** MCP 工具级限流规则 */
export interface McpToolRateLimitRule {
  tool_pattern: string;
  capacity: number;
  refill_per_sec: number;
  per_caller?: boolean;
}

/** MCP 工具级治理配置 */
export interface McpToolGovernanceConfig {
  role_header?: string;
  caller_header?: string;
  rbac?: McpToolRbacRule[];
  rate_limits?: McpToolRateLimitRule[];
  audit_enabled?: boolean;
}

/** MCP 服务配置与运行态摘要 */
export interface McpServiceSummary {
  id: string;
  enabled: boolean;
  description?: string | null;
  base_path?: string | null;
  endpointPath: string;
  openapi: {
    source: OpenapiLocation;
    include?: string[];
    exclude?: string[];
  };
  upstream?: string | null;
  tool_governance?: McpToolGovernanceConfig;
  toolCount: number;
  healthy: boolean;
  errorMsg?: string | null;
}

/** MCP 服务提交载荷（与后端 McpServiceConfig 对齐） */
export interface McpServicePayload {
  id: string;
  enabled: boolean;
  description: string | null;
  base_path: string | null;
  openapi: {
    source: OpenapiLocation;
    include: string[];
    exclude: string[];
  };
  upstream: string | null;
  tool_governance?: McpToolGovernanceConfig;
}

/** MCP 工具参数 JSON Schema 属性 */
export interface McpToolSchemaProperty {
  type?: string;
  description?: string;
  [key: string]: unknown;
}

/** MCP 工具入参 JSON Schema 摘要 */
export interface McpToolInputSchema {
  properties?: Record<string, McpToolSchemaProperty>;
  required?: string[];
  [key: string]: unknown;
}

/** MCP 工具项（兼容 camelCase 与 snake_case 字段） */
export interface McpToolItem {
  name: string;
  description?: string;
  inputSchema?: McpToolInputSchema;
  input_schema?: McpToolInputSchema;
}

/** 用户列表项 */
export interface UserView {
  username: string;
  role: 'admin' | 'user';
  createdAt: number;
  updatedAt: number;
}

/** 运行监控指标 */
export interface SystemMetrics {
  activeRequests: number;
  wsActiveConnections: number;
  routesCount: number;
  configRebuildFailures: number;
  routeMatchFailures: number;
  authFailClosedTotal?: number;
  requestsTotal: Array<{ route: string; method: string; status: string; value: number }>;
  upstreamErrors: Array<{ route: string; errorType: string; value: number }>;
  pluginShortCircuits: Array<{ route: string; plugin: string; status: string; value: number }>;
  requestDuration: Array<{
    route: string;
    method: string;
    count: number;
    sum: number;
    avgDurationMs: number;
  }>;
  cpuSecondsTotal: number;
  memoryResidentBytes: number;
  memoryVirtualBytes: number;
  /** 网关宿主机总物理内存（字节），旧版本节点可能缺省为 0 */
  systemMemoryTotalBytes?: number;
  /** 网关宿主机逻辑 CPU 核数，旧版本节点可能缺省为 0 */
  cpuCores?: number;
  openFds: number;
  maxFds: number;
}

/** 网关监听端口信息 */
export interface PortInfo {
  enabled: boolean;
  port: number;
}

/** 网关系统信息快照 */
export interface SystemInfo {
  version: string;
  buildProfile: string;
  startedAtMs: number;
  http: PortInfo;
  tls: PortInfo;
  observability: PortInfo;
  pingoraThreads?: number;
  connectTimeoutSecs?: number;
  readTimeoutSecs?: number;
  writeTimeoutSecs?: number;
  idleTimeoutSecs?: number;
  tcpKeepaliveIdleSecs?: number;
  tcpKeepaliveIntervalSecs?: number;
  tcpKeepaliveCount?: number;
  dynamicRoute: boolean;
  dynamicConfigType: string;
  dynamicConfigDetail: string;
  discoveryTypes: string[];
  logLevel: string;
  logFormat: string;
}

/** 当前登录用户信息 */
export interface UserInfo {
  username: string;
  displayName: string;
  type: string;
  avatarUrl: string;
  gatewayProtocol: string;
  gatewayPort: number;
}

/** 登录响应 */
export interface LoginResponse {
  token: string;
  user: UserInfo;
}

export type {
  ConfigApplyEntityFailure,
  ConfigApplyEntityKind,
  ConfigApplyFailure,
  ConfigApplyFailureCategory,
  ConfigApplyPendingReason,
  ConfigApplyState,
  ConfigApplyStatus,
  ActiveStaticSite,
  NodeConfigApplyStatus,
  ConfigStatusReport,
} from '../utils/configStatusTypes.ts';
export type {
  PrecompressedEncoding,
  StaticCacheRule,
  StaticSiteConfig,
} from '../utils/staticSiteTypes.ts';

export type { RouteDefinitionDto, RouteTimeoutConfig };

/** 节点选择器选项 */
export interface NodeOption {
  nodeId: string;
  online: boolean;
}

/** 节点选项响应（附带控制台运行模式） */
export interface NodeOptionsResponse {
  nodes: NodeOption[];
}

export type {
  AuditLogEntry,
  AuditLogFilterState,
  AuditStatusFilter,
  AuditStatusTone,
  AuditTimeRangePreset,
} from '../utils/auditLog.ts';

export type {
  ClusterNodeFilterState,
  ClusterNodeOverviewItem,
  ClusterNodesOverview,
  ClusterNodesSummary,
  NodeConfigSyncState,
  NodeOnlineFilter,
  NodeStatusTone,
} from '../utils/clusterNodes.ts';
