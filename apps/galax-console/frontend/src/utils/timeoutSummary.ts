import type { RouteTimeoutConfig } from './routeCodec.ts';

/** 将路由/服务级超时配置格式化为只读摘要文案。 */
export function summarizeTimeout(timeout?: RouteTimeoutConfig | null): string {
  if (!timeout) {
    return '继承全局默认配置';
  }
  const parts: string[] = [];
  if (timeout.connect != null) parts.push(`建连 ${timeout.connect} 秒`);
  if (timeout.read != null) parts.push(`读 ${timeout.read} 秒`);
  if (timeout.write != null) parts.push(`写 ${timeout.write} 秒`);
  if (timeout.idle != null) parts.push(`空闲 ${timeout.idle} 秒`);
  return parts.length > 0 ? parts.join(' / ') : '继承全局默认配置';
}

/** 将 TCP Keepalive 配置格式化为只读摘要文案。 */
export function summarizeKeepalive(timeout?: RouteTimeoutConfig | null): string {
  const keepalive = timeout?.tcp_keepalive;
  if (!keepalive) {
    return '未启用';
  }
  const parts: string[] = [];
  if (keepalive.idle != null) parts.push(`空闲 ${keepalive.idle} 秒`);
  if (keepalive.interval != null) parts.push(`间隔 ${keepalive.interval} 秒`);
  if (keepalive.count != null) parts.push(`最大失败 ${keepalive.count} 次`);
  return parts.length > 0 ? parts.join(' / ') : '未启用';
}
