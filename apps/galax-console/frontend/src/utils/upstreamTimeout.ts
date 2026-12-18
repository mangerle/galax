import type { RouteTimeoutConfig } from './routeCodec.ts';

/** 上游连接超时与 TCP Keepalive 表单模型。 */
export interface TimeoutFormModel {
  connect?: number;
  read?: number;
  write?: number;
  idle?: number;
  tcpKeepalive: {
    idle?: number;
    interval?: number;
    count?: number;
  };
}

/** 创建空白超时表单模型。 */
export function createEmptyTimeoutForm(): TimeoutFormModel {
  return {
    connect: undefined,
    read: undefined,
    write: undefined,
    idle: undefined,
    tcpKeepalive: {
      idle: undefined,
      interval: undefined,
      count: undefined,
    },
  };
}

/** 将后端超时配置回填到表单模型，返回开关初始状态。 */
export function hydrateTimeoutForm(
  target: TimeoutFormModel,
  source?: RouteTimeoutConfig | null
): { enabled: boolean; keepaliveEnabled: boolean } {
  if (!source) {
    Object.assign(target, createEmptyTimeoutForm());
    return { enabled: false, keepaliveEnabled: false };
  }
  target.connect = source.connect ?? undefined;
  target.read = source.read ?? undefined;
  target.write = source.write ?? undefined;
  target.idle = source.idle ?? undefined;
  const tk = source.tcp_keepalive;
  target.tcpKeepalive = {
    idle: tk?.idle ?? undefined,
    interval: tk?.interval ?? undefined,
    count: tk?.count ?? undefined,
  };
  const keepaliveEnabled = Boolean(tk && (tk.idle || tk.interval || tk.count));
  return { enabled: true, keepaliveEnabled };
}

/**
 * 将超时表单序列化为后端 `TimeoutConfig`。
 * 只要 Keepalive 开关开启且 idle/interval/count 任一字段有效即序列化，修复旧实现仅检查 idle 导致静默丢弃的问题。
 */
export function serializeTimeoutForm(
  form: TimeoutFormModel,
  enabled: boolean,
  keepaliveEnabled: boolean
): RouteTimeoutConfig | undefined {
  if (!enabled) return undefined;
  const tk = form.tcpKeepalive;
  const hasKeepalive = keepaliveEnabled && Boolean(tk.idle || tk.interval || tk.count);
  const timeout: RouteTimeoutConfig = {};
  if (form.connect) timeout.connect = form.connect;
  if (form.read) timeout.read = form.read;
  if (form.write) timeout.write = form.write;
  if (form.idle) timeout.idle = form.idle;
  if (hasKeepalive) {
    timeout.tcp_keepalive = {};
    if (tk.idle) timeout.tcp_keepalive.idle = tk.idle;
    if (tk.interval) timeout.tcp_keepalive.interval = tk.interval;
    if (tk.count) timeout.tcp_keepalive.count = tk.count;
  }
  return Object.keys(timeout).length > 0 ? timeout : undefined;
}
