import type { DiscoverySourceSummary, DiscoverySourceType } from '../../../types/console';

/** 静态服务实例表单项 */
export interface InstanceForm {
  ip: string;
  port: number | undefined;
  weight: number;
  metadata: { key: string; value: string }[];
}

/** 静态服务表单项 */
export interface ServiceForm {
  name: string;
  instances: InstanceForm[];
}

/** 静态发现源子表单 */
export interface StaticSourceForm {
  services: ServiceForm[];
}

/** Nacos 发现源子表单 */
export interface NacosSourceForm {
  server_addr: string;
  namespace: string;
  group: string;
  username: string;
  password: string;
}

/** Eureka 发现源子表单 */
export interface EurekaSourceForm {
  service_urls: { url: string }[];
  refresh_interval_secs: number;
  username: string;
  password: string;
}

/** DNS 发现源子表单 */
export interface DnsSourceForm {
  service_name: string;
  domain: string;
  port: number | undefined;
  resolve_interval_secs: number;
  ip_version: string;
}

/** 发现源表单完整状态 */
export interface DiscoveryFormState {
  type: DiscoverySourceType;
  id: string;
  enabled: boolean;
  staticConfig: StaticSourceForm;
  nacosConfig: NacosSourceForm;
  eurekaConfig: EurekaSourceForm;
  dnsConfig: DnsSourceForm;
}

/** 表单校验与载荷构建结果 */
export type BuildPayloadResult =
  | { ok: true; payload: Record<string, unknown> }
  | { ok: false; warning: string };

interface CommonSourceFields {
  id: string;
  enabled: boolean;
}

/** 创建空静态实例项 */
export const createEmptyInstance = (): InstanceForm => ({
  ip: '',
  port: undefined,
  weight: 100,
  metadata: [],
});

/** 创建空静态服务项 */
export const createEmptyService = (): ServiceForm => ({
  name: '',
  instances: [createEmptyInstance()],
});

/** 创建空静态发现源表单 */
export const createEmptyStaticForm = (): StaticSourceForm => ({
  services: [createEmptyService()],
});

/** 创建空 Nacos 发现源表单 */
export const createEmptyNacosForm = (): NacosSourceForm => ({
  server_addr: '',
  namespace: '',
  group: '',
  username: '',
  password: '',
});

/** 创建空 Eureka 发现源表单 */
export const createEmptyEurekaForm = (): EurekaSourceForm => ({
  service_urls: [{ url: '' }],
  refresh_interval_secs: 5,
  username: '',
  password: '',
});

/** 创建空 DNS 发现源表单 */
export const createEmptyDnsForm = (): DnsSourceForm => ({
  service_name: '',
  domain: '',
  port: undefined,
  resolve_interval_secs: 30,
  ip_version: 'ipv4',
});

/** 创建默认发现源表单状态 */
export const createEmptyDiscoveryForm = (): DiscoveryFormState => ({
  type: 'Static',
  id: '',
  enabled: true,
  staticConfig: createEmptyStaticForm(),
  nacosConfig: createEmptyNacosForm(),
  eurekaConfig: createEmptyEurekaForm(),
  dnsConfig: createEmptyDnsForm(),
});

/** 从后端摘要记录回填发现源表单状态 */
export const hydrateDiscoveryForm = (record: DiscoverySourceSummary): DiscoveryFormState => {
  const c = (record.config || {}) as Record<string, any>;
  const services: ServiceForm[] = c.services
    ? Object.entries(c.services).map(([name, insts]: [string, any]) => ({
        name,
        instances: (insts || []).map((inst: any) => ({
          ip: inst.ip || '',
          port: inst.port,
          weight: inst.weight ?? 100,
          metadata: Object.entries(inst.metadata || {}).map(([k, v]: [string, any]) => ({
            key: k,
            value: String(v ?? ''),
          })),
        })),
      }))
    : [];
  const eurekaUrls = (c.service_urls || []).map((u: string) => ({ url: u }));

  return {
    type: record.type,
    id: record.id,
    enabled: record.enabled !== false,
    staticConfig: {
      services: services.length ? services : [createEmptyService()],
    },
    nacosConfig: {
      server_addr: c.server_addr || '',
      namespace: c.namespace || '',
      group: c.group || '',
      username: c.username || '',
      password: record.type === 'Nacos' && c.password === '******' ? '******' : '',
    },
    eurekaConfig: {
      service_urls: eurekaUrls.length ? eurekaUrls : [{ url: '' }],
      refresh_interval_secs: c.refresh_interval_secs ?? 5,
      username: c.username || '',
      password: record.type === 'Eureka' && c.password === '******' ? '******' : '',
    },
    dnsConfig: {
      service_name: c.service_name || '',
      domain: c.domain || '',
      port: c.port ?? undefined,
      resolve_interval_secs: c.resolve_interval_secs ?? 30,
      ip_version: c.ip_version || 'ipv4',
    },
  };
};

/** 校验并构建 Static 发现源提交载荷 */
export const buildStaticPayload = (
  common: CommonSourceFields,
  form: StaticSourceForm
): BuildPayloadResult => {
  const services: Record<string, unknown[]> = {};
  for (const svc of form.services) {
    if (!svc.name) {
      return { ok: false, warning: '请填写服务名' };
    }
    for (const inst of svc.instances) {
      if (!inst.ip || !inst.port) {
        return { ok: false, warning: `服务 [${svc.name}] 的实例 IP 和端口不能为空` };
      }
    }
    services[svc.name] = svc.instances.map((inst) => {
      const metadata: Record<string, string> = {};
      for (const m of inst.metadata) {
        if (m.key) metadata[m.key] = m.value;
      }
      return { ip: inst.ip, port: Number(inst.port), weight: inst.weight, metadata };
    });
  }
  return {
    ok: true,
    payload: { type: 'Static', id: common.id, enabled: common.enabled, services },
  };
};

/** 校验并构建 DNS 发现源提交载荷 */
export const buildDnsPayload = (
  common: CommonSourceFields,
  form: DnsSourceForm
): BuildPayloadResult => {
  if (!form.service_name) {
    return { ok: false, warning: '请填写服务名' };
  }
  if (!form.domain) {
    return { ok: false, warning: '请填写域名' };
  }
  return {
    ok: true,
    payload: {
      type: 'Dns',
      id: common.id,
      enabled: common.enabled,
      service_name: form.service_name,
      domain: form.domain,
      port: form.port ?? null,
      resolve_interval_secs: form.resolve_interval_secs,
      ip_version: form.ip_version,
    },
  };
};

/** 校验并构建 Eureka 发现源提交载荷 */
export const buildEurekaPayload = (
  common: CommonSourceFields,
  form: EurekaSourceForm
): BuildPayloadResult => {
  const urls = form.service_urls.map((item) => item.url.trim()).filter(Boolean);
  if (urls.length === 0) {
    return { ok: false, warning: '请至少填写一个 Eureka 服务器 URL' };
  }
  return {
    ok: true,
    payload: {
      type: 'Eureka',
      id: common.id,
      enabled: common.enabled,
      service_urls: urls,
      refresh_interval_secs: form.refresh_interval_secs || 5,
      username: form.username || null,
      password: form.password || null,
    },
  };
};

/** 校验并构建 Nacos 发现源提交载荷 */
export const buildNacosPayload = (
  common: CommonSourceFields,
  form: NacosSourceForm
): BuildPayloadResult => {
  if (!form.server_addr.trim()) {
    return { ok: false, warning: '请填写 Nacos 服务器地址' };
  }
  return {
    ok: true,
    payload: {
      type: 'Nacos',
      id: common.id,
      enabled: common.enabled,
      server_addr: form.server_addr.trim(),
      namespace: form.namespace || null,
      group: form.group || null,
      username: form.username || null,
      password: form.password || null,
    },
  };
};

/** 统一校验发现源表单并构建提交载荷 */
export const buildDiscoveryPayload = (form: DiscoveryFormState): BuildPayloadResult => {
  if (!form.id) {
    return { ok: false, warning: '请填写 ID' };
  }
  const common: CommonSourceFields = { id: form.id, enabled: form.enabled };
  switch (form.type) {
    case 'Static':
      return buildStaticPayload(common, form.staticConfig);
    case 'Dns':
      return buildDnsPayload(common, form.dnsConfig);
    case 'Eureka':
      return buildEurekaPayload(common, form.eurekaConfig);
    case 'Nacos':
      return buildNacosPayload(common, form.nacosConfig);
  }
};
