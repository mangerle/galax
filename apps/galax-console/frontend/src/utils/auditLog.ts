/**
 * 审计日志纯类型契约、展示映射与查询参数构造工具。
 *
 * 保持零 Vue / Ant Design 依赖，供页面组件与 `node:test` 纯函数单测直接共享。
 */

/** 语义标签色调（与 `StatusTag.vue` 保持一致）。 */
export type AuditStatusTone =
  | 'success'
  | 'warning'
  | 'danger'
  | 'info'
  | 'primary'
  | 'violet'
  | 'neutral';

/** 审计日志单条记录（与后端 `AuditLogEntry` JSON 字段对齐）。 */
export interface AuditLogEntry {
  id: number;
  username: string;
  action: string;
  method: string;
  path: string;
  statusCode: number;
  detail: string;
  createdAt: number;
}

/** 审计日志执行结果过滤分类。 */
export type AuditStatusFilter = 'success' | 'failed';

/** 审计日志快捷时间区间预设。 */
export type AuditTimeRangePreset = 'all' | '1h' | '24h' | '7d' | '30d';

/** 审计日志页面筛选状态。 */
export interface AuditLogFilterState {
  username: string;
  action: string | undefined;
  method: string | undefined;
  status: AuditStatusFilter | undefined;
  timeRange: AuditTimeRangePreset;
}

export const AUDIT_ACTION_OPTIONS: Array<{ label: string; value: string }> = [
  { label: '配置变更', value: 'config_change' },
  { label: '用户管理', value: 'user_management' },
  { label: '个人账号操作', value: 'user_self_service' },
  { label: '会话操作', value: 'session' },
  { label: '登录成功', value: 'login_success' },
  { label: '登录失败', value: 'login_failed' },
  { label: '初始化管理员', value: 'setup_init' },
];

export const AUDIT_METHOD_OPTIONS: Array<{ label: string; value: string }> = [
  { label: 'POST', value: 'POST' },
  { label: 'PUT', value: 'PUT' },
  { label: 'DELETE', value: 'DELETE' },
  { label: 'PATCH', value: 'PATCH' },
];

export const AUDIT_STATUS_OPTIONS: Array<{ label: string; value: AuditStatusFilter }> = [
  { label: '成功（< 400）', value: 'success' },
  { label: '失败（>= 400）', value: 'failed' },
];

export const AUDIT_TIME_RANGE_OPTIONS: Array<{ label: string; value: AuditTimeRangePreset }> = [
  { label: '全部时间', value: 'all' },
  { label: '最近 1 小时', value: '1h' },
  { label: '最近 24 小时', value: '24h' },
  { label: '最近 7 天', value: '7d' },
  { label: '最近 30 天', value: '30d' },
];

const METHOD_ACTION_LABELS: Record<string, string> = {
  POST: '创建/提交',
  PUT: '更新',
  DELETE: '删除',
  PATCH: '部分更新',
};

const CATEGORY_ACTION_META: Record<string, { label: string; tone: AuditStatusTone }> = {
  config_change: { label: '配置变更', tone: 'primary' },
  user_management: { label: '用户管理', tone: 'violet' },
  user_self_service: { label: '个人账号操作', tone: 'info' },
  session: { label: '会话操作', tone: 'neutral' },
};

const TIME_RANGE_SECONDS: Record<Exclude<AuditTimeRangePreset, 'all'>, number> = {
  '1h': 3600,
  '24h': 24 * 3600,
  '7d': 7 * 24 * 3600,
  '30d': 30 * 24 * 3600,
};

/** 将原始审计动作编码映射为可读中文标签与语义色调。 */
export function formatAuditAction(action: string): { label: string; tone: AuditStatusTone } {
  if (action === 'login_success') {
    return { label: '登录成功', tone: 'success' };
  }
  if (action === 'login_failed') {
    return { label: '登录失败', tone: 'danger' };
  }
  if (action === 'setup_init') {
    return { label: '初始化管理员', tone: 'warning' };
  }
  const sepIndex = action.indexOf(':');
  if (sepIndex > 0) {
    const category = action.slice(0, sepIndex);
    const suffix = action.slice(sepIndex + 1).toUpperCase();
    const meta = CATEGORY_ACTION_META[category];
    if (meta) {
      const verb = METHOD_ACTION_LABELS[suffix] ?? suffix;
      return { label: `${meta.label} · ${verb}`, tone: meta.tone };
    }
  }
  const exactMeta = CATEGORY_ACTION_META[action];
  if (exactMeta) {
    return exactMeta;
  }
  return { label: action || '未知操作', tone: 'neutral' };
}

/** 按 HTTP 状态码映射结果标签与色调。 */
export function auditStatusMeta(statusCode: number): { label: string; tone: AuditStatusTone } {
  if (statusCode >= 500) {
    return { label: `${statusCode} 服务端错误`, tone: 'danger' };
  }
  if (statusCode >= 400) {
    return { label: `${statusCode} 失败`, tone: 'warning' };
  }
  if (statusCode >= 200 && statusCode < 400) {
    return { label: `${statusCode} 成功`, tone: 'success' };
  }
  return { label: String(statusCode), tone: 'neutral' };
}

/** 按 HTTP 方法映射展示色调。 */
export function auditMethodTone(method: string): AuditStatusTone {
  switch (method.toUpperCase()) {
    case 'POST':
      return 'success';
    case 'PUT':
    case 'PATCH':
      return 'primary';
    case 'DELETE':
      return 'danger';
    default:
      return 'neutral';
  }
}

/** 将快捷时间范围枚举转换为 Unix 秒上下界。 */
export function resolveAuditTimeBounds(
  preset: AuditTimeRangePreset,
  nowSecs: number
): { startAt?: number; endAt?: number } {
  if (preset === 'all') {
    return {};
  }
  const windowSecs = TIME_RANGE_SECONDS[preset];
  const safeNow = Math.max(0, Math.floor(nowSecs));
  return {
    startAt: Math.max(0, safeNow - windowSecs),
    endAt: safeNow,
  };
}

/** 构造 `GET /api/audit-logs` 请求查询参数（过滤空值并按游标分页）。 */
export function buildAuditQueryParams(
  filter: AuditLogFilterState,
  nowSecs: number,
  limit: number,
  beforeId?: number
): Record<string, string | number> {
  const params: Record<string, string | number> = {
    limit: Math.max(1, Math.min(500, Math.floor(limit))),
  };
  const username = filter.username.trim();
  if (username) {
    params.username = username;
  }
  if (filter.action) {
    params.action = filter.action;
  }
  if (filter.method) {
    params.method = filter.method;
  }
  if (filter.status) {
    params.status = filter.status;
  }
  const { startAt, endAt } = resolveAuditTimeBounds(filter.timeRange, nowSecs);
  if (startAt != null) {
    params.start_at = startAt;
  }
  if (endAt != null) {
    params.end_at = endAt;
  }
  if (beforeId != null && beforeId > 0) {
    params.before_id = beforeId;
  }
  return params;
}

/** 计算下一页游标 `before_id`（取当前结果中最小正整数 id）。 */
export function nextAuditBeforeId(entries: AuditLogEntry[]): number | undefined {
  let minId: number | undefined;
  for (const entry of entries) {
    if (entry.id > 0 && (minId == null || entry.id < minId)) {
      minId = entry.id;
    }
  }
  return minId;
}
