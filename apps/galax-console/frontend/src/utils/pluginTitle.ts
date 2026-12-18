/**
 * 去除插件标题末尾的英文标识符括号，例如
 * “自适应过载保护 (AdaptiveConcurrency)” -> “自适应过载保护”。
 *
 * 仅移除末尾括号内由字母、数字、下划线或中划线组成的插件内部标识；
 * 标题中的常规技术名词（如 API、JWT、gRPC）保持不变。
 */
export function formatPluginTitle(title: string, fallback = ''): string {
  const trimmed = (title || '').trim();
  if (!trimmed) {
    return fallback;
  }
  const stripped = trimmed.replace(/\s*[（(]\s*[A-Za-z0-9_-]+\s*[）)]\s*$/, '').trim();
  return stripped || fallback || trimmed;
}
