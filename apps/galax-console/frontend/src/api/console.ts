import { http } from '../utils/request';
import type {
  AuditLogEntry,
  CertificateSummary,
  ClusterNodesOverview,
  ConfigStatusReport,
  DiscoverySourceSummary,
  DomainConfig,
  LoginResponse,
  McpServicePayload,
  McpServiceSummary,
  McpToolItem,
  NodeOptionsResponse,
  PluginConfigPayload,
  PluginViewItem,
  RouteDefinitionDto,
  ServiceConfigPayload,
  ServiceNameItem,
  ServiceSummary,
  StaticSiteConfig,
  SystemInfo,
  SystemMetrics,
  UserInfo,
  UserView,
} from '../types/console';

/** 路由管理 API */
export const routeApi = {
  list: () => http.get<RouteDefinitionDto[]>('/routes'),
  create: (payload: RouteDefinitionDto) => http.post('/routes', payload),
  update: (id: string, payload: RouteDefinitionDto) =>
    http.put(`/routes/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => http.delete(`/routes/${encodeURIComponent(id)}`),
  listPlugins: (id: string, enabledOnly = false) =>
    http.get<PluginViewItem[]>(`/routes/${encodeURIComponent(id)}/plugins`, {
      params: enabledOnly ? { enabled_only: true } : undefined,
    }),
  updatePlugin: (id: string, pluginName: string, payload: PluginConfigPayload) =>
    http.put(
      `/routes/${encodeURIComponent(id)}/plugins/${encodeURIComponent(pluginName)}`,
      payload
    ),
};

/** 全局插件 API */
export const pluginApi = {
  listGlobal: () => http.get<PluginViewItem[]>('/global-plugins'),
  updateGlobal: (name: string, payload: PluginConfigPayload) =>
    http.put(`/global-plugins/${encodeURIComponent(name)}`, payload),
  testRuleExpr: (payload: {
    expression: string
    mode: 'bool' | 'value'
    phase: 'route_match' | 'request' | 'response'
    method: string
    path: string
    host: string
    clientIp: string
    headers: Record<string, string>
    query: Record<string, string>
    responseStatus: string
    responseHeaders: Record<string, string>
  }) =>
    http.post<{
      compiled: boolean
      compileError?: string | null
      matched?: boolean | null
      evaluatedValue?: string | null
    }>('/plugins/rule-expr/test', payload),
};

/** 服务管理 API */
export const serviceApi = {
  list: () => http.get<ServiceSummary[]>('/services'),
  listNames: () => http.get<ServiceNameItem[]>('/services/names'),
  updateConfig: (name: string, payload: ServiceConfigPayload) =>
    http.put(`/services/${encodeURIComponent(name)}`, payload),
};

/** 服务发现源 API */
export const discoveryApi = {
  list: () => http.get<DiscoverySourceSummary[]>('/discovery-sources'),
  create: (payload: Record<string, unknown>) => http.post('/discovery-sources', payload),
  update: (id: string, payload: Record<string, unknown>) =>
    http.put(`/discovery-sources/${encodeURIComponent(id)}`, payload),
  toggle: (id: string, enabled: boolean) =>
    http.post(`/discovery-sources/${encodeURIComponent(id)}/toggle`, { enabled }),
  remove: (id: string) => http.delete(`/discovery-sources/${encodeURIComponent(id)}`),
};

/** 静态资源站点 API */
export const staticSiteApi = {
  list: () => http.get<StaticSiteConfig[]>('/static-sites'),
  listNames: () => http.get<string[]>('/static-sites/names'),
  create: (payload: StaticSiteConfig) => http.post('/static-sites', payload),
  update: (id: string, payload: StaticSiteConfig) =>
    http.put(`/static-sites/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => http.delete(`/static-sites/${encodeURIComponent(id)}`),
};

/** 域名与证书 API */
export const domainApi = {
  list: () => http.get<DomainConfig[]>('/domains'),
  create: (payload: DomainConfig) => http.post('/domains', payload),
  update: (host: string, payload: DomainConfig) =>
    http.put(`/domains/${encodeURIComponent(host)}`, payload),
  remove: (host: string) => http.delete(`/domains/${encodeURIComponent(host)}`),
};

export const certificateApi = {
  list: () => http.get<CertificateSummary[]>('/tls-certificates'),
  listNames: () => http.get<string[]>('/tls-certificates/names'),
  create: (payload: { id: string; cert: string; key: string }) =>
    http.post('/tls-certificates', payload),
  update: (id: string, payload: { id: string; cert: string; key: string }) =>
    http.put(`/tls-certificates/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => http.delete(`/tls-certificates/${encodeURIComponent(id)}`),
};

/** MCP 服务 API */
export const mcpApi = {
  list: () => http.get<McpServiceSummary[]>('/mcp/services'),
  create: (payload: McpServicePayload) => http.post('/mcp/services', payload),
  update: (id: string, payload: McpServicePayload) =>
    http.put(`/mcp/services/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => http.delete(`/mcp/services/${encodeURIComponent(id)}`),
  listTools: (id: string) =>
    http.get<McpToolItem[]>(`/mcp/services/${encodeURIComponent(id)}/tools`),
};

/** 用户与监控 API */
export const userApi = {
  list: () => http.get<UserView[]>('/users'),
  create: (payload: { username: string; password: string; role: 'admin' | 'user' }) =>
    http.post('/users', payload),
  update: (username: string, payload: { password?: string; role?: 'admin' | 'user' }) =>
    http.put(`/users/${encodeURIComponent(username)}`, payload),
  remove: (username: string) => http.delete(`/users/${encodeURIComponent(username)}`),
  changeOwnPassword: (payload: { oldPassword: string; newPassword: string }) =>
    http.put('/user/password', payload),
};

export const metricsApi = {
  getSystemMetrics: () => http.get<SystemMetrics>('/system/metrics'),
};

/** 认证与系统信息 API */
export const authApi = {
  setupStatus: () => http.get<{ initialized: boolean }>('/setup/status'),
  setupInit: (payload: { username: string; password: string }) =>
    http.post<LoginResponse>('/setup/init', payload),
  login: (payload: { username: string; password: string; remember: boolean }) =>
    http.post<LoginResponse>('/session/login', payload),
  logout: () => http.post('/session/logout'),
  userInfo: () => http.get<UserInfo>('/user/info'),
};

export const systemApi = {
  getInfo: () => http.get<SystemInfo>('/system/info'),
  getConfigStatus: () => http.get<ConfigStatusReport>('/system/config-status'),
};

/** 节点注册、选择器与治理概览 API */
export const nodeApi = {
  listOptions: () => http.get<NodeOptionsResponse>('/nodes/options'),
  overview: () => http.get<ClusterNodesOverview>('/nodes/overview'),
};

/** 审计日志查询 API（仅管理员） */
export const auditApi = {
  list: (params?: Record<string, string | number>) =>
    http.get<AuditLogEntry[]>('/audit-logs', { params }),
};

/** HTTP/JSON ↔ gRPC 自动转码类型与 API */
export type ProtoDescriptorSourceDto =
  | { type: 'file'; path: string }
  | { type: 'inline_base64'; content: string };

export interface GrpcHttpBindingOverrideDto {
  full_method: string;
  http_method: string;
  path: string;
  body?: string | null;
  response_body?: string | null;
}

export interface GrpcTranscodeServiceDto {
  id: string;
  enabled: boolean;
  upstream: string;
  descriptor: ProtoDescriptorSourceDto;
  services: string[];
  custom_bindings: GrpcHttpBindingOverrideDto[];
  max_request_body_bytes?: number;
  max_response_frame_bytes?: number;
}

export interface InspectedHttpBindingDto {
  http_method: string;
  path: string;
  body?: string | null;
  response_body?: string | null;
  source: 'annotation' | 'custom' | string;
}

export interface InspectedRpcMethodDto {
  service_name: string;
  method_name: string;
  full_method: string;
  input_type: string;
  output_type: string;
  is_server_streaming: boolean;
  is_client_streaming: boolean;
  bindings: InspectedHttpBindingDto[];
}

export interface DescriptorInspectionDto {
  services: string[];
  methods: InspectedRpcMethodDto[];
}

export interface GrpcReflectResultDto {
  descriptor_base64: string;
  file_count: number;
  reflection_version: string;
  inspection: DescriptorInspectionDto;
}

export const grpcTranscodeApi = {
  list: () => http.get<GrpcTranscodeServiceDto[]>('/grpc-transcode'),
  create: (payload: GrpcTranscodeServiceDto) => http.post('/grpc-transcode', payload),
  update: (id: string, payload: GrpcTranscodeServiceDto) =>
    http.put(`/grpc-transcode/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => http.delete(`/grpc-transcode/${encodeURIComponent(id)}`),
  inspect: (payload: {
    descriptor: ProtoDescriptorSourceDto;
    services?: string[];
    custom_bindings?: GrpcHttpBindingOverrideDto[];
  }) => http.post<DescriptorInspectionDto>('/grpc-transcode/inspect', payload),
  reflect: (payload: {
    upstream: string;
    services?: string[];
    custom_bindings?: GrpcHttpBindingOverrideDto[];
  }) => http.post<GrpcReflectResultDto>('/grpc-transcode/reflect', payload),
};
