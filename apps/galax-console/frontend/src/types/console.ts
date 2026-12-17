import type { RouteDefinitionDto, RouteTimeoutConfig } from '../utils/routeCodec';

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
}

/** 服务级配置更新载荷 */
export interface ServiceConfigPayload {
  lb_policy: string;
  protocol: string;
  tls: boolean;
  health_check: HealthCheckConfig | null;
  timeout: RouteTimeoutConfig | null;
}

/** 服务发现源类型 */
export type DiscoverySourceType = 'Static' | 'Nacos' | 'Eureka' | 'Dns';

/** 服务发现源展示数据 */
export interface DiscoverySourceSummary {
  id: string;
  type: DiscoverySourceType;
  enabled: boolean;
  active: boolean;
  config: Record<string, unknown>;
}

/** 域名配置 */
export interface DomainConfig {
  host: string;
  https_mode: 'off' | 'on' | 'force';
  certificate_id: string | null;
}

/** 静态资源预压缩编码 */
export type PrecompressedEncoding = 'br' | 'gzip';

/** 静态站点缓存规则：按请求路径前缀首个命中生效 */
export interface StaticCacheRule {
  prefix: string;
  value: string;
}

/** 静态资源站点配置（与后端 galax-model::StaticSiteConfig 对齐） */
export interface StaticSiteConfig {
  id: string;
  root: string;
  index: string;
  spa_fallback: boolean;
  precompressed?: PrecompressedEncoding[];
  cache_control?: StaticCacheRule[];
  headers?: Record<string, string>;
  not_found?: string | null;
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
  toolCount: number;
  healthy: boolean;
  errorMsg?: string | null;
}

/** 用户列表项 */
export interface UserView {
  username: string;
  role: 'admin' | 'user';
  createdAt: number;
  updatedAt: number;
}

/** 节点配置生效状态分类 */
export type ConfigApplyState =
  | 'starting'
  | 'publishing'
  | 'applied'
  | 'pending'
  | 'failed'
  | 'draining';

/** 处于 Pending 状态时的结构化原因 */
export type ConfigApplyPendingReason =
  | 'revision_pending'
  | 'pending_dimensions'
  | 'discovery_sync_failed';

/** 配置发布失败分类代码（与后端共享稳定枚举） */
export type ConfigApplyFailureCategory =
  | 'static_site_config_invalid'
  | 'static_site_root_not_found'
  | 'static_site_root_invalid'
  | 'static_site_root_not_directory'
  | 'static_site_root_forbidden'
  | 'route_compile'
  | 'config_compile'
  | 'discovery_sync'
  | 'concurrency_exhausted';

/** 失败归属实体类型 */
export type ConfigApplyEntityKind = 'static_site' | 'route' | 'config';

/** 配置发布失败的实体级明细 */
export interface ConfigApplyEntityFailure {
  entityType: ConfigApplyEntityKind;
  entityId: string;
  reason: string;
  detail?: string | null;
}

/** 配置发布失败详情 */
export interface ConfigApplyFailure {
  category: ConfigApplyFailureCategory;
  message: string;
  attemptedRevision: number;
  occurredAtMs: number;
  entities: ConfigApplyEntityFailure[];
}

/** 当前生效静态站点摘要 */
export interface ActiveStaticSite {
  id: string;
  configuredRoot: string;
  resolvedRoot: string;
}

/** 节点动态配置发布与生效状态 */
export interface ConfigApplyStatus {
  state: ConfigApplyState;
  pendingReason?: ConfigApplyPendingReason | null;
  lifecycle: string;
  activeGeneration: number;
  activeRevision: number;
  desiredRevision?: number | null;
  activeRoutesCount: number;
  activeStaticSites: ActiveStaticSite[];
  lastAttemptRevision?: number | null;
  lastSuccessRevision?: number | null;
  lastSuccessGeneration?: number | null;
  lastSuccessAtMs?: number | null;
  failureCount: number;
  pendingDimensions: string[];
  lastFailure?: ConfigApplyFailure | null;
}

/** 单节点生效状态查询结果 */
export interface NodeConfigApplyStatus {
  nodeId: string;
  status?: ConfigApplyStatus | null;
  error?: string | null;
}

/** 控制台节点配置生效状态报告 */
export interface ConfigStatusReport {
  configRevision: number;
  nodes: NodeConfigApplyStatus[];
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
