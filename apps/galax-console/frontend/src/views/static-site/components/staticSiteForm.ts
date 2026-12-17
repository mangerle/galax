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
  if (trimmed.startsWith('/') || trimmed.includes('\\')) {
    return `${label}必须是相对站点根目录的路径，且不得包含反斜杠`;
  }
  const segments = trimmed.split('/');
  if (segments.some((segment) => segment === '' || segment === '.' || segment === '..')) {
    return `${label}不得包含空路径段、. 或 ..`;
  }
  return null;
}

function buildCacheRules(
  rows: CacheRuleRow[]
): { rules: StaticCacheRule[] } | { error: string } {
  const rules: StaticCacheRule[] = [];
  for (let index = 0; index < rows.length; index += 1) {
    const prefix = rows[index].prefix.trim();
    const value = rows[index].value.trim();
    if (!prefix && !value) continue;
    if (!value) {
      return { error: `第 ${index + 1} 条缓存规则的 Cache-Control 值不能为空` };
    }
    const badPrefix =
      prefix.startsWith('/') ||
      prefix.includes('\\') ||
      prefix.split('/').some((segment) => segment === '.' || segment === '..');
    if (badPrefix) {
      return {
        error: `第 ${index + 1} 条缓存规则的路径前缀必须以相对路径书写，不得以 / 开头或包含点段`,
      };
    }
    rules.push({ prefix, value });
  }
  return { rules };
}

function buildHeaders(rows: HeaderRow[]): { headers: Record<string, string> } | { error: string } {
  const headers: Record<string, string> = {};
  for (let index = 0; index < rows.length; index += 1) {
    const name = rows[index].name.trim();
    const value = rows[index].value.trim();
    if (!name && !value) continue;
    if (!name) {
      return { error: `第 ${index + 1} 条响应头的名称不能为空` };
    }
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
  const id = state.id.trim();
  if (!id) return { warning: '请输入站点 ID' };
  if (!/^[A-Za-z0-9_.-]+$/.test(id)) {
    return { warning: '站点 ID 仅支持字母、数字、下划线、中划线和点' };
  }
  const root = state.root.trim();
  if (!root) return { warning: '请输入站点根目录' };
  if (root === '/') return { warning: '站点根目录不能是文件系统根目录 /' };
  const indexError = validateRelativePath('默认首页文件', state.index);
  if (indexError) return { warning: indexError };
  const notFound = state.notFound.trim();
  if (notFound) {
    const notFoundError = validateRelativePath('自定义 404 页面', notFound);
    if (notFoundError) return { warning: notFoundError };
  }
  return { fields: { id, root, index: state.index.trim(), notFound } };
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
