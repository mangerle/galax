import type {
  PrecompressedEncoding,
  StaticCacheRule,
  StaticSiteConfig,
} from '../../../utils/staticSiteTypes.ts';

/** 静态站点表单缓存规则编辑行 */
export interface CacheRuleRow {
  prefix: string;
  value: string;
}

/** 静态站点表单附加响应头编辑行 */
export interface HeaderRow {
  name: string;
  value: string;
}

/** 静态站点表单完整状态 */
export interface StaticSiteFormState {
  id: string;
  root: string;
  index: string;
  spaFallback: boolean;
  precompressed: PrecompressedEncoding[];
  cacheRules: CacheRuleRow[];
  headerRows: HeaderRow[];
  notFound: string;
}

/** 表单校验与载荷构建结果 */
export type BuildStaticSiteResult =
  | { ok: true; payload: StaticSiteConfig }
  | { ok: false; warning: string };

/**
 * 与后端 `RESERVED_STATIC_RESPONSE_HEADERS` 对齐的保留响应头清单。
 * 前端用于尽早提示非法配置，后端校验仍是最终权威。
 */
export const RESERVED_STATIC_RESPONSE_HEADERS: ReadonlySet<string> = new Set([
  'content-length',
  'transfer-encoding',
  'content-type',
  'content-encoding',
  'etag',
  'last-modified',
  'cache-control',
  'accept-ranges',
  'vary',
  'content-range',
]);

const HTTP_HEADER_NAME_PATTERN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
// 与 http::HeaderValue 对齐：拒绝 CR、LF、NUL 等控制字符，允许 HTAB 与可见字符。
const ILLEGAL_HEADER_VALUE_PATTERN = /[\x00-\x08\x0A-\x1F\x7F]/;

/** 判断字符串是否包含非法响应头值控制字符。 */
export function isValidHeaderValue(value: string): boolean {
  return !ILLEGAL_HEADER_VALUE_PATTERN.test(value);
}

/** 预压缩编码可选项（固定 br 优先于 gzip 的展示顺序） */
export const PRECOMPRESSED_OPTIONS: Array<{ label: string; value: PrecompressedEncoding }> = [
  { label: 'br (Brotli，对应 .br 文件)', value: 'br' },
  { label: 'gzip (对应 .gz 文件)', value: 'gzip' },
];

/** 创建空白静态站点表单状态 */
export function createEmptyStaticSiteForm(): StaticSiteFormState {
  return {
    id: '',
    root: '',
    index: 'index.html',
    spaFallback: false,
    precompressed: [],
    cacheRules: [{ prefix: '', value: '' }],
    headerRows: [{ name: '', value: '' }],
    notFound: '',
  };
}

/** 将后端站点配置回填为表单编辑状态 */
export function hydrateStaticSiteForm(record: StaticSiteConfig): StaticSiteFormState {
  const cacheRules = (record.cache_control ?? []).map((rule) => ({
    prefix: rule.prefix ?? '',
    value: rule.value ?? '',
  }));
  const headerEntries = Object.entries(record.headers ?? {});
  return {
    id: record.id ?? '',
    root: record.root ?? '',
    index: record.index || 'index.html',
    spaFallback: record.spa_fallback === true,
    precompressed: [...(record.precompressed ?? [])],
    cacheRules: cacheRules.length ? cacheRules : [{ prefix: '', value: '' }],
    headerRows: headerEntries.length
      ? headerEntries.map(([name, value]) => ({ name, value }))
      : [{ name: '', value: '' }],
    notFound: record.not_found ?? '',
  };
}

function validateRelativePath(label: string, value: string): string | null {
  const trimmed = value.trim();
  if (!trimmed) return `${label}不能为空`;
  if (trimmed.includes('\0') || trimmed.startsWith('/') || trimmed.includes('\\')) {
    return `${label}必须是相对站点根目录的路径，不得包含反斜杠或空字节`;
  }
  const segments = trimmed.split('/');
  if (segments.some((segment) => segment === '' || segment === '.' || segment === '..')) {
    return `${label}不得包含空路径段、. 或 ..`;
  }
  return null;
}

/** 校验站点 ID：必填且仅允许字母、数字、下划线、中划线与点。 */
export function validateStaticSiteId(value: string): string | null {
  const id = value.trim();
  if (!id) return '请输入站点 ID';
  if (!/^[A-Za-z0-9_.-]+$/.test(id)) {
    return '站点 ID 仅支持字母、数字、下划线、中划线和点';
  }
  return null;
}

/** 校验站点根目录：必填且不能为文件系统根目录 /。 */
export function validateStaticSiteRoot(value: string): string | null {
  const root = value.trim();
  if (!root) return '请输入站点根目录';
  if (root.includes('\0')) return '站点根目录不能包含空字节';
  if (root === '/') return '站点根目录不能是文件系统根目录 /';
  return null;
}

/** 校验默认首页相对路径。 */
export function validateStaticSiteIndex(value: string): string | null {
  return validateRelativePath('默认首页文件', value);
}

/** 校验可选的自定义 404 相对路径，空值视为未配置。 */
export function validateStaticSiteNotFound(value: string): string | null {
  const notFound = value.trim();
  if (!notFound) return null;
  return validateRelativePath('自定义 404 页面', notFound);
}

/** 校验缓存规则编辑行，跳过完全空白的占位行。 */
export function validateStaticSiteCacheRules(rows: CacheRuleRow[]): string | null {
  for (let index = 0; index < rows.length; index += 1) {
    const prefix = rows[index].prefix.trim();
    const value = rows[index].value.trim();
    if (!prefix && !value) continue;
    if (!value) {
      return `第 ${index + 1} 条缓存规则的 Cache-Control 值不能为空`;
    }
    if (!isValidHeaderValue(value)) {
      return `第 ${index + 1} 条缓存规则的 Cache-Control 值包含非法控制字符`;
    }
    const badPrefix =
      prefix.startsWith('/') ||
      prefix.includes('\\') ||
      prefix.includes('\0') ||
      prefix.split('/').some((segment) => segment === '.' || segment === '..');
    if (badPrefix) {
      return `第 ${index + 1} 条缓存规则的路径前缀必须以相对路径书写，不得以 / 开头或包含点段`;
    }
  }
  return null;
}

/** 校验附加响应头编辑行，跳过完全空白的占位行。 */
export function validateStaticSiteHeaderRows(rows: HeaderRow[]): string | null {
  for (let index = 0; index < rows.length; index += 1) {
    const name = rows[index].name.trim();
    const value = rows[index].value.trim();
    if (!name && !value) continue;
    if (!name) {
      return `第 ${index + 1} 条响应头的名称不能为空`;
    }
    if (!HTTP_HEADER_NAME_PATTERN.test(name)) {
      return `第 ${index + 1} 条响应头的名称 [${name}] 非法，仅支持合法 HTTP Token 字符`;
    }
    if (RESERVED_STATIC_RESPONSE_HEADERS.has(name.toLowerCase())) {
      return `第 ${index + 1} 条响应头不得覆盖框架保留头 [${name}]`;
    }
    if (!isValidHeaderValue(value)) {
      return `第 ${index + 1} 条响应头的值包含非法控制字符`;
    }
  }
  return null;
}

function buildCacheRules(
  rows: CacheRuleRow[]
): { rules: StaticCacheRule[] } | { error: string } {
  const error = validateStaticSiteCacheRules(rows);
  if (error) return { error };
  const rules: StaticCacheRule[] = [];
  for (const row of rows) {
    const prefix = row.prefix.trim();
    const value = row.value.trim();
    if (!prefix && !value) continue;
    rules.push({ prefix, value });
  }
  return { rules };
}

function buildHeaders(rows: HeaderRow[]): { headers: Record<string, string> } | { error: string } {
  const error = validateStaticSiteHeaderRows(rows);
  if (error) return { error };
  const headers: Record<string, string> = {};
  for (const row of rows) {
    const name = row.name.trim();
    const value = row.value.trim();
    if (!name && !value) continue;
    headers[name] = value;
  }
  return { headers };
}

interface ValidatedBasicFields {
  id: string;
  root: string;
  index: string;
  notFound: string;
}

function validateBasicFields(
  state: StaticSiteFormState
): { fields: ValidatedBasicFields } | { warning: string } {
  const idError = validateStaticSiteId(state.id);
  if (idError) return { warning: idError };
  const rootError = validateStaticSiteRoot(state.root);
  if (rootError) return { warning: rootError };
  const indexError = validateStaticSiteIndex(state.index);
  if (indexError) return { warning: indexError };
  const notFoundError = validateStaticSiteNotFound(state.notFound);
  if (notFoundError) return { warning: notFoundError };
  return {
    fields: {
      id: state.id.trim(),
      root: state.root.trim(),
      index: state.index.trim(),
      notFound: state.notFound.trim(),
    },
  };
}

/** 校验表单状态并构建后端静态站点配置载荷。 */
export function buildStaticSitePayload(state: StaticSiteFormState): BuildStaticSiteResult {
  const basic = validateBasicFields(state);
  if ('warning' in basic) return { ok: false, warning: basic.warning };
  const cacheResult = buildCacheRules(state.cacheRules);
  if ('error' in cacheResult) return { ok: false, warning: cacheResult.error };
  const headerResult = buildHeaders(state.headerRows);
  if ('error' in headerResult) return { ok: false, warning: headerResult.error };
  const { fields } = basic;
  const payload: StaticSiteConfig = {
    id: fields.id,
    root: fields.root,
    index: fields.index,
    spa_fallback: state.spaFallback,
    precompressed: Array.from(new Set(state.precompressed)),
    cache_control: cacheResult.rules,
    headers: headerResult.headers,
  };
  if (fields.notFound) payload.not_found = fields.notFound;
  return { ok: true, payload };
}
