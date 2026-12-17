import type {
  ConfigApplyEntityFailure,
  ConfigApplyFailure,
  ConfigApplyFailureCategory,
  ConfigApplyPendingReason,
  ConfigApplyState,
  ConfigStatusReport,
  NodeConfigApplyStatus,
} from './configStatusTypes.ts';

export type ConfigAlertLevel = 'error' | 'warning' | 'success';

export interface ConfigStatusLine {
  nodeId: string;
  headline: string;
  failure: string;
}

const STATE_LABELS: Record<ConfigApplyState, string> = {
  starting: '启动中',
  publishing: '发布中',
  applied: '已生效',
  pending: '同步中',
  failed: '发布失败（旧代际仍生效）',
  draining: '停机中',
};

const PENDING_REASON_LABELS: Record<ConfigApplyPendingReason, string> = {
  revision_pending: '目标修订号尚未生效',
  pending_dimensions: '存在待重试变更维度',
  discovery_sync_failed: '服务发现源同步失败',
};

const CATEGORY_LABELS: Record<ConfigApplyFailureCategory, string> = {
  static_site_config_invalid: '静态站点配置非法',
  static_site_root_not_found: '静态站点 root 不存在',
  static_site_root_invalid: '静态站点 root 非法',
  static_site_root_not_directory: '静态站点 root 不是目录',
  static_site_root_forbidden: '静态站点 root 被禁止',
  route_compile: '路由编译失败',
  config_compile: '配置编译失败',
  discovery_sync: '发现源同步失败',
  concurrency_exhausted: '并发提交冲突耗尽',
};

const ENTITY_LABELS: Record<string, string> = {
  static_site: '静态站点',
  route: '路由',
  config: '配置',
};

const DIMENSION_LABELS: Record<string, string> = {
  FullReload: '全量重载',
  Routes: '路由',
  GlobalPlugins: '全局插件',
  Services: '服务',
  Tls: 'TLS 证书与域名',
  Mcp: 'MCP',
  Discovery: '服务发现',
  StaticSites: '静态站点',
};

export function stateLabel(state: ConfigApplyState | undefined): string {
  return state ? STATE_LABELS[state] || state : '未知';
}

export function formatConfigTime(ms: number | null | undefined): string {
  if (!ms) return '-';
  return new Date(ms).toLocaleString('zh-CN', { hour12: false });
}

function entityLabel(entity: ConfigApplyEntityFailure): string {
  const type = ENTITY_LABELS[entity.entityType] || entity.entityType;
  const detail = entity.detail ? `（配置值: ${entity.detail}）` : '';
  return `${type} [${entity.entityId}]：${entity.reason}${detail}`;
}

export function formatApplyFailure(failure: ConfigApplyFailure): string {
  const category = CATEGORY_LABELS[failure.category] || failure.category;
  const base = `失败原因 [${category}] ${failure.message}（尝试修订 ${failure.attemptedRevision}，时间 ${formatConfigTime(failure.occurredAtMs)}）`;
  if (!failure.entities?.length) return base;
  return `${base}；${failure.entities.map(entityLabel).join('；')}`;
}

export function buildNodeStatusLines(
  report: ConfigStatusReport | null,
  queryError: string
): ConfigStatusLine[] {
  if (queryError || !report) return [];
  const nodes: NodeConfigApplyStatus[] = report.nodes ?? [];
  return nodes.map((node) => {
    if (node.error || !node.status) {
      return {
        nodeId: node.nodeId,
        headline: `节点 [${node.nodeId}] 状态查询失败`,
        failure: node.error || '节点未返回生效状态',
      };
    }
    const status = node.status;
    const parts = [
      `节点 [${node.nodeId}] ${stateLabel(status.state)}`,
      `生效修订 ${status.activeRevision}（代际 ${status.activeGeneration}）`,
    ];
    if (status.desiredRevision != null) {
      parts.push(`目标修订 ${status.desiredRevision}`);
    }
    if (status.lastSuccessRevision != null && status.lastSuccessGeneration != null) {
      parts.push(
        `最后一次成功发布 修订 ${status.lastSuccessRevision}（代际 ${status.lastSuccessGeneration}，${formatConfigTime(status.lastSuccessAtMs)}）`
      );
    } else {
      parts.push('尚未完成首次成功发布');
    }
    parts.push(`生效路由 ${status.activeRoutesCount} 条`);
    parts.push(`生效静态站点 ${(status.activeStaticSites || []).length} 个`);
    if (status.pendingReason) {
      parts.push(`待收敛原因: ${PENDING_REASON_LABELS[status.pendingReason] || status.pendingReason}`);
    }
    if (status.pendingDimensions?.length) {
      const dims = status.pendingDimensions.map((dim) => DIMENSION_LABELS[dim] || dim);
      parts.push(`待收敛维度: ${dims.join('、')}`);
    }
    if (status.failureCount > 0) {
      parts.push(`累计失败 ${status.failureCount} 次`);
    }
    return {
      nodeId: node.nodeId,
      headline: parts.join('；'),
      failure: status.lastFailure ? formatApplyFailure(status.lastFailure) : '',
    };
  });
}

export function configAlertLevel(
  report: ConfigStatusReport | null,
  queryError: string
): ConfigAlertLevel {
  if (queryError) return 'error';
  const nodes = report?.nodes ?? [];
  if (nodes.length === 0) return 'warning';
  if (nodes.some((node) => Boolean(node.error) || node.status?.state === 'failed')) {
    return 'error';
  }
  if (
    nodes.some(
      (node) =>
        node.status?.state === 'pending' ||
        node.status?.state === 'starting' ||
        node.status?.state === 'publishing' ||
        node.status?.state === 'draining'
    )
  ) {
    return 'warning';
  }
  return 'success';
}

export function configSummaryMessage(
  report: ConfigStatusReport | null,
  queryError: string
): string {
  if (queryError) return '无法获取节点配置生效状态';
  const nodes = report?.nodes ?? [];
  if (nodes.length === 0) return '当前没有在线的网关节点可查询配置生效状态';
  const level = configAlertLevel(report, queryError);
  if (level === 'error') return '配置发布失败，网关已保留最后一次成功代际继续服务';
  if (level === 'warning') {
    const publishing = nodes.some((node) => node.status?.state === 'publishing');
    const draining = nodes.some((node) => node.status?.state === 'draining');
    if (publishing) return '配置正在发布中，请稍候';
    if (draining) return '网关节点正在优雅停机';
    return '配置正在同步收敛，请稍候';
  }
  return '所有目标节点的配置均已生效';
}

export function configShortState(
  report: ConfigStatusReport | null,
  queryError: string
): string {
  if (queryError) return '配置状态未知';
  const nodes = report?.nodes ?? [];
  if (nodes.length === 0) return '无在线节点';
  const level = configAlertLevel(report, queryError);
  if (level === 'error') return '配置发布失败';
  if (level === 'warning') {
    if (nodes.some((node) => node.status?.state === 'publishing')) return '配置发布中';
    if (nodes.some((node) => node.status?.state === 'draining')) return '节点停机中';
    return '配置同步中';
  }
  return '配置已生效';
}
