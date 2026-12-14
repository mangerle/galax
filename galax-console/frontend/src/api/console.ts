import request from '../utils/request';
import type {
  CertificateSummary,
  DiscoverySourceSummary,
  DomainConfig,
  LoginResponse,
  McpServiceSummary,
  PluginConfigPayload,
  PluginViewItem,
  RouteDefinitionDto,
  ServiceConfigPayload,
  ServiceNameItem,
  ServiceSummary,
  SystemInfo,
  SystemMetrics,
  UserView,
} from '../types/console';

/** 路由管理 API */
export const routeApi = {
  list: () => request.get<RouteDefinitionDto[]>('/routes') as unknown as Promise<RouteDefinitionDto[]>,
  create: (payload: RouteDefinitionDto) => request.post('/routes', payload),
  update: (id: string, payload: RouteDefinitionDto) =>
    request.put(`/routes/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => request.delete(`/routes/${encodeURIComponent(id)}`),
  listPlugins: (id: string, enabledOnly = false) =>
    request.get<PluginViewItem[]>(`/routes/${encodeURIComponent(id)}/plugins`, {
      params: enabledOnly ? { enabled_only: true } : undefined,
    }) as unknown as Promise<PluginViewItem[]>,
  updatePlugin: (id: string, pluginName: string, payload: PluginConfigPayload) =>
    request.put(
      `/routes/${encodeURIComponent(id)}/plugins/${encodeURIComponent(pluginName)}`,
      payload
    ),
};

/** 全局插件 API */
export const pluginApi = {
  listGlobal: () =>
    request.get<PluginViewItem[]>('/global-plugins') as unknown as Promise<PluginViewItem[]>,
  updateGlobal: (name: string, payload: PluginConfigPayload) =>
    request.put(`/global-plugins/${encodeURIComponent(name)}`, payload),
};

/** 服务管理 API */
export const serviceApi = {
  list: () => request.get<ServiceSummary[]>('/services') as unknown as Promise<ServiceSummary[]>,
  listNames: () =>
    request.get<ServiceNameItem[]>('/services/names') as unknown as Promise<ServiceNameItem[]>,
  updateConfig: (name: string, payload: ServiceConfigPayload) =>
    request.put(`/services/${encodeURIComponent(name)}`, payload),
};

/** 服务发现源 API */
export const discoveryApi = {
  list: () =>
    request.get<DiscoverySourceSummary[]>('/discovery-sources') as unknown as Promise<
      DiscoverySourceSummary[]
    >,
  create: (payload: Record<string, unknown>) => request.post('/discovery-sources', payload),
  update: (id: string, payload: Record<string, unknown>) =>
    request.put(`/discovery-sources/${encodeURIComponent(id)}`, payload),
  toggle: (id: string, enabled: boolean) =>
    request.post(`/discovery-sources/${encodeURIComponent(id)}/toggle`, { enabled }),
  remove: (id: string) => request.delete(`/discovery-sources/${encodeURIComponent(id)}`),
};

/** 域名与证书 API */
export const domainApi = {
  list: () => request.get<DomainConfig[]>('/domains') as unknown as Promise<DomainConfig[]>,
  create: (payload: DomainConfig) => request.post('/domains', payload),
  update: (host: string, payload: DomainConfig) =>
    request.put(`/domains/${encodeURIComponent(host)}`, payload),
  remove: (host: string) => request.delete(`/domains/${encodeURIComponent(host)}`),
};

export const certificateApi = {
  list: () =>
    request.get<CertificateSummary[]>('/tls-certificates') as unknown as Promise<
      CertificateSummary[]
    >,
  listNames: () =>
    request.get<string[]>('/tls-certificates/names') as unknown as Promise<string[]>,
  create: (payload: { id: string; cert: string; key: string }) =>
    request.post('/tls-certificates', payload),
  update: (id: string, payload: { id: string; cert: string; key: string }) =>
    request.put(`/tls-certificates/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => request.delete(`/tls-certificates/${encodeURIComponent(id)}`),
};

/** MCP 服务 API */
export const mcpApi = {
  list: () =>
    request.get<McpServiceSummary[]>('/mcp/services') as unknown as Promise<McpServiceSummary[]>,
  create: (payload: Record<string, unknown>) => request.post('/mcp/services', payload),
  update: (id: string, payload: Record<string, unknown>) =>
    request.put(`/mcp/services/${encodeURIComponent(id)}`, payload),
  remove: (id: string) => request.delete(`/mcp/services/${encodeURIComponent(id)}`),
  listTools: (id: string) =>
    request.get<unknown[]>(`/mcp/services/${encodeURIComponent(id)}/tools`) as unknown as Promise<
      unknown[]
    >,
};

/** 用户与监控 API */
export const userApi = {
  list: () => request.get<UserView[]>('/users') as unknown as Promise<UserView[]>,
  create: (payload: { username: string; password: string; role: 'admin' | 'user' }) =>
    request.post('/users', payload),
  update: (username: string, payload: { password?: string; role?: 'admin' | 'user' }) =>
    request.put(`/users/${encodeURIComponent(username)}`, payload),
  remove: (username: string) => request.delete(`/users/${encodeURIComponent(username)}`),
  changeOwnPassword: (payload: { oldPassword: string; newPassword: string }) =>
    request.put('/user/password', payload),
};

export const metricsApi = {
  getSystemMetrics: () =>
    request.get<SystemMetrics>('/system/metrics') as unknown as Promise<SystemMetrics>,
};

/** 认证与系统信息 API */
export const authApi = {
  setupStatus: () =>
    request.get<{ initialized: boolean }>('/setup/status') as unknown as Promise<{
      initialized: boolean;
    }>,
  setupInit: (payload: { username: string; password: string }) =>
    request.post<LoginResponse>('/setup/init', payload) as unknown as Promise<LoginResponse>,
  login: (payload: { username: string; password: string; remember: boolean }) =>
    request.post<LoginResponse>('/session/login', payload) as unknown as Promise<LoginResponse>,
  logout: () => request.post('/session/logout'),
};

export const systemApi = {
  getInfo: () => request.get<SystemInfo>('/system/info') as unknown as Promise<SystemInfo>,
};
