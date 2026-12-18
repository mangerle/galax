import type { RouteView } from './routeCodec.ts';

/** 路由上游类型中文标签，供筛选条件与列表、详情共用。 */
export const ROUTE_UPSTREAM_TYPE_LABELS: Record<RouteView['upstreamType'], string> = {
  lb: '负载均衡',
  direct: '静态直连',
  static: '静态站点',
};

/** 返回路由上游目标标识：负载均衡为服务名，直连为主机地址，静态站点为站点 ID。 */
export function routeTargetName(route: RouteView): string {
  if (route.upstreamType === 'lb') return route.serviceName;
  if (route.upstreamType === 'direct') return route.directHost;
  if (route.upstreamType === 'static') return route.staticSiteName;
  return '';
}

/** 返回路由协议类型展示文本，例如 HTTP、HTTPS (TLS)。 */
export function routeProtocolLabel(route: RouteView): string {
  return `${(route.scheme || 'http').toUpperCase()}${route.tls ? ' (TLS)' : ''}`;
}

/** 将路由多值字段拼接为单行摘要，空值返回空字符串由调用方决定缺省占位。 */
export function joinRouteValues(values: string[] | undefined, separator = ', '): string {
  return (values ?? []).join(separator);
}
