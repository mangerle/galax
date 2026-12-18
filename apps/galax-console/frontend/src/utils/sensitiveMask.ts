const SENSITIVE_KEY_PATTERN = /pass(word)?|secret|token|api[-_]?key/i;

/** 按字段名判断是否为敏感配置，命中时在只读视图中统一脱敏展示。 */
export function maskSensitiveValue(key: string, value: unknown): string {
  if (SENSITIVE_KEY_PATTERN.test(key)) {
    return '******';
  }
  return value == null ? '' : String(value);
}
