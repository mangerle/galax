import {
  routeFormToDef,
  type HostMatcherRaw,
  type RouteDefinitionDto,
  type RouteView,
  type StaticMountMode,
  type UiMatchItem,
} from '../../../utils/routeCodec.ts';
import {
  createEmptyRetryForm,
  hydrateRetryForm,
  serializeRetryForm,
  type RetryFormModel,
} from '../../../utils/upstreamRetry.ts';
import {
  createEmptyTimeoutForm,
  hydrateTimeoutForm,
  serializeTimeoutForm,
  type TimeoutFormModel,
} from '../../../utils/upstreamTimeout.ts';

/** 直连地址支持的协议前缀（回填拆解与提交拼接共用同一清单）。 */
export const DIRECT_PREFIXES = [
  'http://',
  'https://',
  'h2c://',
  'h2://',
  'ws://',
  'wss://',
] as const;

/** 路由编辑表单完整状态（可直接参与脏检查快照与回填）。 */
export interface RouteFormState {
  name: string;
  order: number;
  domains: string[];
  hostMatcher: HostMatcherRaw | null;
  paths: string[];
  methods: string[];
  headers: UiMatchItem[];
  queries: UiMatchItem[];
  expr: string;
  stripPrefix: number | null;
  stripIndex: number | null;
  timeout: TimeoutFormModel;
  timeoutEnabled: boolean;
  keepaliveEnabled: boolean;
  retry: RetryFormModel;
  retryEnabled: boolean;
  grpcWeb: boolean;
  upstreamType: 'lb' | 'direct' | 'static';
  serviceName: string;
  directHost: string;
  directProtocol: string;
  staticSiteName: string;
  staticMount: StaticMountMode;
  scheme: 'http' | 'h2' | 'websocket';
  tls: boolean;
}

function createEmptyMatchItem(): UiMatchItem {
  return { key: '', matchType: 'EQUAL', matchValue: '' };
}

function cloneMatchItems(items: UiMatchItem[] | undefined): UiMatchItem[] {
  if (!items?.length) {
    return [createEmptyMatchItem()];
  }
  return items.map((item) => ({ ...item }));
}

/** 创建空白路由表单状态。 */
export function createEmptyRouteForm(): RouteFormState {
  return {
    name: '',
    order: 0,
    domains: [],
    hostMatcher: null,
    paths: [''],
    methods: [],
    headers: [createEmptyMatchItem()],
    queries: [createEmptyMatchItem()],
    expr: '',
    stripPrefix: null,
    stripIndex: null,
    timeout: createEmptyTimeoutForm(),
    timeoutEnabled: false,
    keepaliveEnabled: false,
    retry: createEmptyRetryForm(),
    retryEnabled: false,
    grpcWeb: false,
    upstreamType: 'lb',
    serviceName: '',
    directHost: '',
    directProtocol: 'http://',
    staticSiteName: '',
    staticMount: 'root',
    scheme: 'http',
    tls: false,
  };
}

/** 将直连 URI 拆解为协议前缀与主机部分。 */
export function splitDirectHost(raw: string): { protocol: string; host: string } {
  const lower = raw.toLowerCase();
  for (const prefix of DIRECT_PREFIXES) {
    if (lower.startsWith(prefix)) {
      return { protocol: prefix, host: raw.slice(prefix.length) };
    }
  }
  return { protocol: 'http://', host: raw };
}

/** 拼接直连协议与主机；若用户重复输入协议前缀会自动剥离。 */
export function joinDirectHost(protocol: string, host: string): string {
  const { host: bareHost } = splitDirectHost(host.trim());
  return `${protocol}${bareHost}`;
}

/** 从路由视图回填表单状态。 */
export function hydrateRouteForm(record: RouteView): RouteFormState {
  const timeout = createEmptyTimeoutForm();
  const timeoutState = hydrateTimeoutForm(timeout, record.timeout);
  const retry = createEmptyRetryForm();
  const retryEnabled = hydrateRetryForm(retry, record.retry);
  const direct = splitDirectHost(record.directHost || '');
  return {
    name: record.name,
    order: record.order ?? 0,
    domains: record.domains ? [...record.domains] : [],
    hostMatcher: record.hostMatcher
      ? record.hostMatcher.type === 'Regex'
        ? { type: 'Regex', pattern: record.hostMatcher.pattern }
        : { type: 'Prefix', value: record.hostMatcher.value }
      : null,
    paths: record.paths?.length ? [...record.paths] : ['/'],
    methods: record.methods ? [...record.methods] : [],
    headers: cloneMatchItems(record.headers),
    queries: cloneMatchItems(record.queries),
    expr: record.expr || '',
    stripPrefix: record.stripPrefix ?? null,
    stripIndex: record.stripIndex ?? null,
    timeout,
    timeoutEnabled: timeoutState.enabled,
    keepaliveEnabled: timeoutState.keepaliveEnabled,
    retry,
    retryEnabled,
    grpcWeb: Boolean(record.grpcWeb),
    upstreamType: record.upstreamType || 'lb',
    serviceName: record.serviceName || '',
    directHost: direct.host,
    directProtocol: direct.protocol,
    staticSiteName: record.staticSiteName || '',
    staticMount: record.staticMount || 'root',
    scheme: record.scheme || 'http',
    tls: Boolean(record.tls),
  };
}

/** 校验匹配路径：至少填写一条非空路径。 */
export function validateRoutePaths(paths: string[] | undefined): string | null {
  const validPaths = (paths || []).map((path) => path.trim()).filter((path) => path.length > 0);
  if (validPaths.length === 0) {
    return '请至少填写一条非空匹配路径';
  }
  return null;
}

/** 生成原始 Host 匹配器提示文案。 */
export function describeHostMatcher(matcher: HostMatcherRaw | null): string {
  if (!matcher) return '';
  if (matcher.type === 'Regex' && matcher.pattern) {
    return `该路由含原始 Host 正则 ${matcher.pattern}，保存时原样保留（无法在域名列表中编辑）`;
  }
  if (matcher.type === 'Prefix' && matcher.value) {
    return `该路由含 Host 前缀匹配 ${matcher.value}*，保存时原样保留（无法在域名列表中编辑）`;
  }
  return '该路由含原始 Host 匹配器，保存时原样保留';
}

/** 生成静态站点 alias 挂载路径建议提示。 */
export function describeAliasPathHint(form: RouteFormState): string {
  if (form.upstreamType !== 'static' || form.staticMount !== 'alias') {
    return '';
  }
  const paths = form.paths.map((path) => path.trim()).filter((path) => path.length > 0);
  const exactPaths = paths.filter((path) => !path.endsWith('/**'));
  if (exactPaths.length === 0) {
    return '';
  }
  return `Alias 挂载建议将路径谓词写为 /前缀/**：当前 ${exactPaths.join('、')} 仅匹配精确路径，带尾斜杠或子路径请求（如 /test/、/test/a.js）不会命中该路由。`;
}

/** 将完整表单状态转换为后端路由定义载荷（不修改表单状态）。 */
export function buildRouteDefinition(form: RouteFormState): RouteDefinitionDto {
  const directHostVal =
    form.upstreamType === 'direct' ? joinDirectHost(form.directProtocol, form.directHost) : '';
  return routeFormToDef({
    name: form.name,
    order: form.order,
    domains: form.domains,
    hostMatcher: form.hostMatcher,
    paths: form.paths,
    methods: form.methods,
    headers: form.headers,
    queries: form.queries,
    expr: form.expr,
    stripPrefix: form.stripPrefix,
    stripIndex: form.stripIndex,
    timeout:
      serializeTimeoutForm(form.timeout, form.timeoutEnabled, form.keepaliveEnabled) ?? null,
    retry: serializeRetryForm(form.retry, form.retryEnabled) ?? null,
    grpcWeb: form.grpcWeb,
    upstreamType: form.upstreamType,
    serviceName: form.serviceName,
    directHostVal,
    staticSiteName: form.staticSiteName,
    staticMount: form.staticMount,
    scheme: form.scheme,
    tls: form.tls,
  });
}
