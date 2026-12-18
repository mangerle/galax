import type { OpenapiLocation } from '../types/console.ts';

/** 将 MCP 规范来源格式化为列表与详情共用的单行摘要。 */
export function formatOpenapiSource(source?: OpenapiLocation): string {
  if (!source) {
    return '-';
  }
  if (source.type === 'local') {
    return `本地: ${source.path}`;
  }
  if (source.type === 'remote') {
    return `远程: ${source.url}`;
  }
  return `内联文本 (${source.content.length} 字符)`;
}
