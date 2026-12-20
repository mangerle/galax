import type { DiscoverySourceSummary, DiscoverySourceType } from '../../../types/console.ts';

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

/** Kubernetes EndpointSlice 发现源子表单 */
export interface KubernetesSourceForm {
  namespace: string;
  label_selector: string;
  api_server: string;
  bearer_token: string;
  ca_cert_path: string;
  insecure_skip_tls_verify: boolean;
  refresh_interval_secs: number;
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
  kubernetesConfig: KubernetesSourceForm;
}

/** 表单校验与载荷构建结果 */
export type BuildPayloadResult =
  | { ok: true; payload: Record<string, unknown> }
  | { ok: false; warning: string };

interface CommonSourceFields {
  id: string;
  enabled: boolean;
}

interface RawInstance {
  ip?: string;
  port?: number;
  weight?: number;
  metadata?: Record<string, unknown>;
}

function asRecord(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function hydrateServiceForms(rawServices: unknown): ServiceForm[] {
  const serviceMap = asRecord(rawServices);
  return Object.entries(serviceMap).map(([name, rawInstances]) => {
    const list = Array.isArray(rawInstances) ? rawInstances : [];
    return {
      name,
      instances: list.map((rawInstance) => {
        const inst = asRecord(rawInstance) as RawInstance;
        return {
          ip: typeof inst.ip === 'string' ? inst.ip : '',
          port: typeof inst.port === 'number' ? inst.port : undefined,
          weight: typeof inst.weight === 'number' ? inst.weight : 100,
          metadata: Object.entries(asRecord(inst.metadata)).map(([key, value]) => ({
            key,
            value: String(value ?? ''),
          })),
        };
      }),
    };
  });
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

/** 创建空 Kubernetes 发现源表单 */
export const createEmptyKubernetesForm = (): KubernetesSourceForm => ({
  namespace: '',
  label_selector: '',
  api_server: '',
  bearer_token: '',
  ca_cert_path: '',
  insecure_skip_tls_verify: false,
  refresh_interval_secs: 5,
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
  kubernetesConfig: createEmptyKubernetesForm(),
});

/** 从后端摘要记录回填发现源表单状态 */
export const hydrateDiscoveryForm = (record: DiscoverySourceSummary): DiscoveryFormState => {
  const c = asRecord(record.config);
  const services = hydrateServiceForms(c.services);
  const rawEurekaUrls = Array.isArray(c.service_urls) ? c.service_urls : [];
  const eurekaUrls = rawEurekaUrls.map((url) => ({ url: String(url ?? '') }));
  const password = typeof c.password === 'string' ? c.password : '';
  const bearerToken = typeof c.bearer_token === 'string' ? c.bearer_token : '';

  return {
    type: record.type,
    id: record.id,
    enabled: record.enabled !== false,
    staticConfig: {
      services: services.length ? services : [createEmptyService()],
    },
    nacosConfig: {
      server_addr: typeof c.server_addr === 'string' ? c.server_addr : '',
      namespace: typeof c.namespace === 'string' ? c.namespace : '',
      group: typeof c.group === 'string' ? c.group : '',
      username: typeof c.username === 'string' ? c.username : '',
      password: record.type === 'Nacos' && password === '******' ? '******' : '',
    },
    eurekaConfig: {
      service_urls: eurekaUrls.length ? eurekaUrls : [{ url: '' }],
      refresh_interval_secs: typeof c.refresh_interval_secs === 'number' ? c.refresh_interval_secs : 5,
      username: typeof c.username === 'string' ? c.username : '',
      password: record.type === 'Eureka' && password === '******' ? '******' : '',
    },
    dnsConfig: {
      service_name: typeof c.service_name === 'string' ? c.service_name : '',
      domain: typeof c.domain === 'string' ? c.domain : '',
      port: typeof c.port === 'number' ? c.port : undefined,
      resolve_interval_secs: typeof c.resolve_interval_secs === 'number' ? c.resolve_interval_secs : 30,
      ip_version: typeof c.ip_version === 'string' ? c.ip_version : 'ipv4',
    },
    kubernetesConfig: {
      namespace: typeof c.namespace === 'string' ? c.namespace : '',
      label_selector: typeof c.label_selector === 'string' ? c.label_selector : '',
      api_server: typeof c.api_server === 'string' ? c.api_server : '',
      bearer_token: record.type === 'Kubernetes' && bearerToken === '******' ? '******' : '',
      ca_cert_path: typeof c.ca_cert_path === 'string' ? c.ca_cert_path : '',
      insecure_skip_tls_verify: Boolean(c.insecure_skip_tls_verify),
      refresh_interval_secs: typeof c.refresh_interval_secs === 'number' ? c.refresh_interval_secs : 5,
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

/** 校验并构建 Kubernetes EndpointSlice 发现源提交载荷 */
export const buildKubernetesPayload = (
  common: CommonSourceFields,
  form: KubernetesSourceForm
): BuildPayloadResult => ({
  ok: true,
  payload: {
    type: 'Kubernetes',
    id: common.id,
    enabled: common.enabled,
    namespace: form.namespace.trim() || null,
    label_selector: form.label_selector.trim() || null,
    api_server: form.api_server.trim() || null,
    bearer_token: form.bearer_token.trim() || null,
    ca_cert_path: form.ca_cert_path.trim() || null,
    insecure_skip_tls_verify: form.insecure_skip_tls_verify,
    refresh_interval_secs: form.refresh_interval_secs || 5,
  },
});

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
    case 'Kubernetes':
      return buildKubernetesPayload(common, form.kubernetesConfig);
  }
};
