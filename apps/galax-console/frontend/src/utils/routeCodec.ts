/**
 * 路由配置模型（`galax-model::RouteDefinition`）与前端表单视图之间的无损编解码器。
 *
 * 后端接口 `/api/routes` 直接采用 `galax-model::RouteDefinition` 原生契约，
 * 域名提取、LB/直连 URI 拆解及断言映射统一在前端 UI 视图层完成，避免后端维护重复 DTO。
 */

import type { RetryConfig } from '../types/console.ts';

export interface RouteHeaderMatch {
  match: 'exact' | 'prefix' | 'regex';
  value: string;
}

export interface RouteTimeoutConfig {
  connect?: number | null;
  read?: number | null;
  write?: number | null;
  idle?: number | null;
  tcp_keepalive?: {
    idle?: number | null;
    interval?: number | null;
    count?: number | null;
  } | null;
}

export interface RoutePredicates {
  path?: string[];
  method?: string[];
  header?: Record<string, RouteHeaderMatch>;
  /** 后端原生域名断言（支持精确域名与 *.example.com 通配），与 header.Host 分离存储 */
  host?: string[];
  query?: Record<string, RouteHeaderMatch>;
  /** CEL 风格复杂路由匹配表达式 */
  expr?: string;
}

export interface RouteDefinitionDto {
  id: string;
  uri: string;
  order?: number;
  predicates?: RoutePredicates;
  plugins?: unknown[];
  strip_prefix?: number | null;
  strip_index?: number | null;
  static_mount?: StaticMountMode | null;
  timeout?: RouteTimeoutConfig | null;
  retry?: RetryConfig | null;
  grpc_web?: boolean;
}

/** 静态资源路由挂载语义：root 按完整请求路径映射，alias 自动裁剪匹配到的挂载前缀。 */
export type StaticMountMode = 'root' | 'alias';

export interface UiMatchItem {
  key: string;
  matchType: 'EQUAL' | 'PRE' | 'REGULAR';
  matchValue: string;
}

export type HostMatcherRaw =
  | { type: 'Regex'; pattern: string }
  | { type: 'Prefix'; value: string };

export interface RouteView {
  name: string;
  order: number;
  domains: string[];
  hostMatcher: HostMatcherRaw | null;
  paths: string[];
  methods: string[];
  headers: UiMatchItem[];
  queries: UiMatchItem[];
  expr?: string;
  stripPrefix: number | null;
  stripIndex: number | null;
  timeout: RouteTimeoutConfig | null;
  retry?: RetryConfig | null;
  grpcWeb?: boolean;
  upstreamType: 'lb' | 'direct' | 'static';
  serviceName: string;
  directHost: string;
  staticSiteName: string;
  staticMount: StaticMountMode;
  isWebsocket: boolean;
  scheme: 'http' | 'h2' | 'websocket';
  tls: boolean;
}

const LB_SCHEMES: Array<{ prefix: string; scheme: 'http' | 'h2' | 'websocket'; tls: boolean }> = [
  { prefix: 'lb:wss://', scheme: 'websocket', tls: true },
  { prefix: 'lb:ws://', scheme: 'websocket', tls: false },
  { prefix: 'lb:h2c://', scheme: 'h2', tls: false },
  { prefix: 'lb:h2://', scheme: 'h2', tls: true },
  { prefix: 'lbs://', scheme: 'http', tls: true },
  { prefix: 'lb://', scheme: 'http', tls: false },
];

const DIRECT_SCHEMES: Array<{ prefix: string; scheme: 'http' | 'h2' | 'websocket'; tls: boolean }> = [
  { prefix: 'wss://', scheme: 'websocket', tls: true },
  { prefix: 'ws://', scheme: 'websocket', tls: false },
  { prefix: 'h2c://', scheme: 'h2', tls: false },
  { prefix: 'h2://', scheme: 'h2', tls: true },
  { prefix: 'https://', scheme: 'http', tls: true },
  { prefix: 'http://', scheme: 'http', tls: false },
];

function decodeMatchType(match: RouteHeaderMatch['match']): UiMatchItem['matchType'] {
  if (match === 'prefix') return 'PRE';
  if (match === 'regex') return 'REGULAR';
  return 'EQUAL';
}

function encodeMatchType(matchType: string): RouteHeaderMatch['match'] {
  if (matchType === 'PRE') return 'prefix';
  if (matchType === 'REGULAR') return 'regex';
  return 'exact';
}

function escapeRegexLiteral(literal: string): string {
  return literal.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function parseSimpleHostRegex(pattern: string): string[] | null {
  let clean = pattern.trim();
  const prefixMatch = clean.match(/^(?:\(\?i\))?\^\(([^()]+)\)\(\?:\\:\(\\d|[^)]+\)\)\?\$$/);
  if (prefixMatch) {
    clean = prefixMatch[1];
  } else {
    if (clean.startsWith('(?i)')) clean = clean.slice(4);
    if (clean.startsWith('^')) clean = clean.slice(1);
    clean = clean.replace(/\(\?:\\:\\d\{1,5\}\)\?\$$/, '');
    if (clean.endsWith('$')) clean = clean.slice(0, -1);
    if (clean.startsWith('(') && clean.endsWith(')')) {
      clean = clean.slice(1, -1);
    }
  }
  const parts = clean.split('|').map((item) => item.replace(/\\\./g, '.').trim());
  const isDomainLike = parts.length > 0 && parts.every((p) => /^[a-zA-Z0-9*.-]+$/.test(p));
  return isDomainLike ? parts : null;
}

export function routeDefToView(def: RouteDefinitionDto): RouteView {
  const lowerUri = def.uri.toLowerCase();
  let upstreamType: 'lb' | 'direct' | 'static' = 'direct';
  let serviceName = '';
  let directHost = def.uri;
  let staticSiteName = '';
  let scheme: 'http' | 'h2' | 'websocket' = 'http';
  let tls = false;

  if (lowerUri.startsWith('static://')) {
    upstreamType = 'static';
    staticSiteName = def.uri.slice('static://'.length);
    directHost = '';
  } else {
    const lbMatched = LB_SCHEMES.find((item) => lowerUri.startsWith(item.prefix));
    if (lbMatched) {
      upstreamType = 'lb';
      serviceName = def.uri.slice(lbMatched.prefix.length);
      directHost = '';
      scheme = lbMatched.scheme;
      tls = lbMatched.tls;
    } else {
      const dirMatched = DIRECT_SCHEMES.find((item) => lowerUri.startsWith(item.prefix));
      if (dirMatched) {
        scheme = dirMatched.scheme;
        tls = dirMatched.tls;
      }
    }
  }

  const domains: string[] = [];
  let hostMatcher: HostMatcherRaw | null = null;
  const headers: UiMatchItem[] = [];
  const queries: UiMatchItem[] = [];

  for (const host of def.predicates?.host ?? []) {
    const trimmed = host.trim();
    if (trimmed.length > 0) domains.push(trimmed);
  }

  const headerMap = def.predicates?.header ?? {};
  for (const [key, rule] of Object.entries(headerMap)) {
    if (key.toLowerCase() === 'host') {
      if (rule.match === 'exact') {
        if (!domains.some((item) => item.toLowerCase() === rule.value.toLowerCase())) {
          domains.push(rule.value);
        }
      } else if (rule.match === 'prefix') {
        hostMatcher = { type: 'Prefix', value: rule.value };
      } else {
        const parsedDomains = parseSimpleHostRegex(rule.value);
        if (parsedDomains) {
          domains.push(...parsedDomains);
        } else {
          hostMatcher = { type: 'Regex', pattern: rule.value };
        }
      }
      continue;
    }
    headers.push({
      key,
      matchType: decodeMatchType(rule.match),
      matchValue: rule.value,
    });
  }

  const queryMap = def.predicates?.query ?? {};
  for (const [key, rule] of Object.entries(queryMap)) {
    queries.push({
      key,
      matchType: decodeMatchType(rule.match),
      matchValue: rule.value,
    });
  }

  return {
    name: def.id,
    order: def.order ?? 0,
    domains,
    hostMatcher,
    paths: def.predicates?.path ? [...def.predicates.path] : [],
    methods: def.predicates?.method ? [...def.predicates.method] : [],
    headers,
    queries,
    expr: def.predicates?.expr ?? '',
    stripPrefix: def.strip_prefix ?? null,
    stripIndex: def.strip_index ?? null,
    timeout: def.timeout ?? null,
    retry: def.retry ?? null,
    grpcWeb: def.grpc_web === true,
    upstreamType,
    serviceName,
    directHost,
    staticSiteName,
    staticMount: def.static_mount === 'alias' ? 'alias' : 'root',
    isWebsocket: scheme === 'websocket',
    scheme,
    tls,
  };
}

export interface RouteFormPayloadInput {
  name: string;
  order: number;
  domains: string[];
  hostMatcher: HostMatcherRaw | null;
  paths: string[];
  methods: string[];
  headers: UiMatchItem[];
  queries: UiMatchItem[];
  expr?: string;
  stripPrefix: number | null;
  stripIndex: number | null;
  timeout: RouteTimeoutConfig | null;
  retry?: RetryConfig | null;
  grpcWeb?: boolean;
  upstreamType: 'lb' | 'direct' | 'static';
  serviceName: string;
  directHostVal: string;
  staticSiteName?: string;
  staticMount?: StaticMountMode;
  scheme: string;
  tls: boolean;
}

export function buildLbUri(scheme: string, tls: boolean, serviceName: string): string {
  const svc = serviceName.trim();
  if (scheme === 'websocket') {
    return `${tls ? 'lb:wss://' : 'lb:ws://'}${svc}`;
  }
  if (scheme === 'h2') {
    return `${tls ? 'lb:h2://' : 'lb:h2c://'}${svc}`;
  }
  return `${tls ? 'lbs://' : 'lb://'}${svc}`;
}

export function routeFormToDef(input: RouteFormPayloadInput): RouteDefinitionDto {
  const uri =
    input.upstreamType === 'lb'
      ? buildLbUri(input.scheme, input.tls, input.serviceName)
      : input.upstreamType === 'static'
        ? `static://${(input.staticSiteName ?? '').trim()}`
        : input.directHostVal.trim();

  const header: Record<string, RouteHeaderMatch> = {};
  const cleanDomains = Array.from(
    new Set(input.domains.map((d) => d.trim()).filter((d) => d.length > 0))
  );
  if (cleanDomains.length > 0 && input.hostMatcher) {
    // 原路由含非简单域名 Host 匹配器且用户又新增了普通域名时，将两者合并为复合正则，避免丢弃原始匹配器
    const escaped = cleanDomains.map(escapeRegexLiteral);
    const domainsPattern = `(?i:^(?:${escaped.join('|')})(?::\\d{1,5})?$)`;
    const basePattern =
      input.hostMatcher.type === 'Prefix'
        ? `^${escapeRegexLiteral(input.hostMatcher.value)}`
        : input.hostMatcher.pattern;
    header['Host'] = {
      match: 'regex',
      value: `(?:${basePattern})|${domainsPattern}`,
    };
  } else if (input.hostMatcher) {
    if (input.hostMatcher.type === 'Prefix') {
      header['Host'] = { match: 'prefix', value: input.hostMatcher.value };
    } else {
      header['Host'] = { match: 'regex', value: input.hostMatcher.pattern };
    }
  }

  for (const h of input.headers) {
    const key = h.key.trim();
    if (!key) continue;
    header[key] = {
      match: encodeMatchType(h.matchType),
      value: h.matchValue,
    };
  }

  const query: Record<string, RouteHeaderMatch> = {};
  for (const q of input.queries) {
    const key = q.key.trim();
    if (!key) continue;
    query[key] = {
      match: encodeMatchType(q.matchType),
      value: q.matchValue,
    };
  }

  const predicates: RoutePredicates = {};
  const cleanPaths = input.paths.map((p) => p.trim()).filter((p) => p.length > 0);
  if (cleanPaths.length > 0) predicates.path = cleanPaths;
  if (input.methods.length > 0) predicates.method = [...input.methods];
  if (cleanDomains.length > 0 && !input.hostMatcher) predicates.host = cleanDomains;
  if (Object.keys(header).length > 0) predicates.header = header;
  if (Object.keys(query).length > 0) predicates.query = query;
  if (input.expr && input.expr.trim().length > 0) predicates.expr = input.expr.trim();

  return {
    id: input.name.trim(),
    uri,
    order: input.order,
    predicates,
    strip_prefix: input.stripPrefix ?? undefined,
    strip_index: input.stripIndex ?? undefined,
    static_mount:
      input.upstreamType === 'static' && input.staticMount === 'alias' ? 'alias' : undefined,
    timeout: input.timeout ?? undefined,
    retry: input.retry ?? undefined,
    grpc_web: input.grpcWeb === true ? true : undefined,
  };
}
