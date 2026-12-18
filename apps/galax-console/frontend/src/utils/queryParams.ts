/** 路由 query 参数读取纯函数：统一字符串、数组、布尔与正整数解析。 */

export type QueryRecord = Record<string, unknown>;

function firstNonEmptyString(value: unknown): string | undefined {
  if (typeof value === 'string') {
    return value;
  }
  if (Array.isArray(value)) {
    for (const item of value) {
      if (typeof item === 'string' && item.length > 0) {
        return item;
      }
    }
  }
  return undefined;
}

/** 读取字符串 query，缺失返回空字符串。 */
export function readQueryString(query: QueryRecord, key: string): string {
  return firstNonEmptyString(query[key]) ?? '';
}

/** 读取可选字符串 query，缺失或空串返回 undefined。 */
export function readQueryOptionalString(query: QueryRecord, key: string): string | undefined {
  const value = firstNonEmptyString(query[key]);
  return value && value.trim() ? value : undefined;
}

/** 读取多值字符串 query（兼容重复参数与单值字符串）。 */
export function readQueryStringList(query: QueryRecord, key: string): string[] {
  const raw = query[key];
  if (raw == null) {
    return [];
  }
  const list = Array.isArray(raw) ? raw : [raw];
  const result: string[] = [];
  for (const item of list) {
    if (typeof item === 'string' && item.trim().length > 0) {
      result.push(item);
    }
  }
  return result;
}

/** 读取布尔 query（true/1 与 false/0），其余返回 undefined。 */
export function readQueryBoolean(query: QueryRecord, key: string): boolean | undefined {
  const value = firstNonEmptyString(query[key]);
  if (value === 'true' || value === '1') return true;
  if (value === 'false' || value === '0') return false;
  return undefined;
}

/** 读取正整数 query，非法或缺失时返回兜底值。 */
export function readQueryPositiveInt(
  query: QueryRecord,
  key: string,
  fallback: number
): number {
  const value = firstNonEmptyString(query[key]);
  if (!value) {
    return fallback;
  }
  const parsed = Number(value);
  return Number.isInteger(parsed) && parsed > 0 ? parsed : fallback;
}
