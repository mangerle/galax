/**
 * 集群节点治理纯类型契约、状态映射、时间格式化与筛选工具。
 *
 * 保持零 Vue / Ant Design 依赖，供页面组件与 `node:test` 纯函数单测直接共享。
 */

import type { ConfigApplyStatus } from './configStatusTypes.ts';

/** 语义标签色调（与 `StatusTag.vue` 保持一致）。 */
export type NodeStatusTone =
  | 'success'
  | 'warning'
  | 'danger'
  | 'info'
  | 'primary'
  | 'violet'
  | 'neutral';

/** 集群视角下单节点的配置收敛状态（与后端 `NodeConfigSyncState` 对齐）。 */
export type NodeConfigSyncState =
  | 'synced'
  | 'pending'
  | 'lagging'
  | 'failed'
  | 'unreachable'
  | 'offline';

/** 集群节点治理汇总指标。 */
export interface ClusterNodesSummary {
  totalNodes: number;
  onlineNodes: number;
  offlineNodes: number;
  syncedNodes: number;
  pendingNodes: number;
  laggingNodes: number;
  failedNodes: number;
  unreachableNodes: number;
  targetRevision?: number | null;
  versionConsistent: boolean;
  uniqueVersions: string[];
}

/** 单个节点治理聚合项。 */
export interface ClusterNodeOverviewItem {
  nodeId: string;
  apiUrl: string;
  version: string;
  startedAt: number;
  lastHeartbeatAt: number;
  metadata: string;
  online: boolean;
  configSyncState: NodeConfigSyncState;
  configStatus?: ConfigApplyStatus | null;
  configError?: string | null;
}

/** 集群节点治理全量响应。 */
export interface ClusterNodesOverview {
  generatedAt: number;
  summary: ClusterNodesSummary;
  nodes: ClusterNodeOverviewItem[];
}

/** 节点在线状态筛选值。 */
export type NodeOnlineFilter = 'online' | 'offline';

/** 集群节点列表筛选状态。 */
export interface ClusterNodeFilterState {
  keyword: string;
  online: NodeOnlineFilter | undefined;
  syncState: NodeConfigSyncState | undefined;
}

export const NODE_ONLINE_OPTIONS: Array<{ label: string; value: NodeOnlineFilter }> = [
  { label: '在线', value: 'online' },
  { label: '离线', value: 'offline' },
];

export const NODE_SYNC_STATE_OPTIONS: Array<{ label: string; value: NodeConfigSyncState }> = [
  { label: '已同步', value: 'synced' },
  { label: '同步中', value: 'pending' },
  { label: '版本滞后', value: 'lagging' },
  { label: '发布失败', value: 'failed' },
  { label: '状态不可达', value: 'unreachable' },
  { label: '离线', value: 'offline' },
];

const SYNC_STATE_META: Record<
  NodeConfigSyncState,
  { label: string; tone: NodeStatusTone; dot: boolean }
> = {
  synced: { label: '已同步', tone: 'success', dot: true },
  pending: { label: '同步中', tone: 'info', dot: true },
  lagging: { label: '版本滞后', tone: 'warning', dot: true },
  failed: { label: '发布失败', tone: 'danger', dot: true },
  unreachable: { label: '状态不可达', tone: 'danger', dot: true },
  offline: { label: '离线', tone: 'neutral', dot: false },
};

/** 映射配置收敛状态的中文标签与视觉样式。 */
export function syncStateMeta(state: NodeConfigSyncState): {
  label: string;
  tone: NodeStatusTone;
  dot: boolean;
} {
  return SYNC_STATE_META[state] ?? { label: state, tone: 'neutral', dot: false };
}

/** 将节点启动时间（Unix 秒）与当前毫秒时间转换为易读运行时长。 */
export function formatNodeUptime(startedAtSecs: number, nowMs: number): string {
  if (!Number.isFinite(startedAtSecs) || startedAtSecs <= 0 || !Number.isFinite(nowMs)) {
    return '-';
  }
  const elapsedSecs = Math.max(0, Math.floor(nowMs / 1000 - startedAtSecs));
  const days = Math.floor(elapsedSecs / 86400);
  const hours = Math.floor((elapsedSecs % 86400) / 3600);
  const mins = Math.floor((elapsedSecs % 3600) / 60);
  if (days > 0) {
    return `${days} 天 ${hours} 小时`;
  }
  if (hours > 0) {
    return `${hours} 小时 ${mins} 分`;
  }
  if (mins > 0) {
    return `${mins} 分 ${elapsedSecs % 60} 秒`;
  }
  return `${elapsedSecs} 秒`;
}

/** 将最近心跳时间（Unix 秒）格式化为相对距今文案。 */
export function formatHeartbeatAge(lastHeartbeatSecs: number, nowMs: number): string {
  if (!Number.isFinite(lastHeartbeatSecs) || lastHeartbeatSecs <= 0 || !Number.isFinite(nowMs)) {
    return '-';
  }
  const ageSecs = Math.max(0, Math.floor(nowMs / 1000 - lastHeartbeatSecs));
  if (ageSecs < 5) {
    return '刚刚';
  }
  if (ageSecs < 60) {
    return `${ageSecs} 秒前`;
  }
  if (ageSecs < 3600) {
    return `${Math.floor(ageSecs / 60)} 分钟前`;
  }
  if (ageSecs < 86400) {
    return `${Math.floor(ageSecs / 3600)} 小时前`;
  }
  return `${Math.floor(ageSecs / 86400)} 天前`;
}

/** 在前端对节点概览列表执行关键词、在线态与同步态筛选。 */
export function filterClusterNodes(
  nodes: ClusterNodeOverviewItem[],
  filter: ClusterNodeFilterState
): ClusterNodeOverviewItem[] {
  const keyword = filter.keyword.trim().toLowerCase();
  return nodes.filter((node) => {
    if (filter.online === 'online' && !node.online) {
      return false;
    }
    if (filter.online === 'offline' && node.online) {
      return false;
    }
    if (filter.syncState && node.configSyncState !== filter.syncState) {
      return false;
    }
    if (keyword) {
      const hay = `${node.nodeId} ${node.apiUrl} ${node.version} ${node.metadata}`.toLowerCase();
      if (!hay.includes(keyword)) {
        return false;
      }
    }
    return true;
  });
}

/** 解析节点上报的 metadata（支持 JSON 对象或 `k=v` 逗号/分号文本），异常时原样兜底。 */
export function parseNodeMetadata(raw: string): Array<{ key: string; value: string }> {
  const trimmed = raw.trim();
  if (!trimmed) {
    return [];
  }
  if (trimmed.startsWith('{')) {
    try {
      const parsed: unknown = JSON.parse(trimmed);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        return Object.entries(parsed as Record<string, unknown>).map(([key, value]) => ({
          key,
          value:
            typeof value === 'string'
              ? value
              : value == null
                ? ''
                : JSON.stringify(value),
        }));
      }
    } catch {
      return [{ key: 'raw', value: trimmed }];
    }
  }
  const pairs: Array<{ key: string; value: string }> = [];
  for (const segment of trimmed.split(/[;,]/)) {
    const part = segment.trim();
    if (!part) {
      continue;
    }
    const eqIndex = part.indexOf('=');
    if (eqIndex > 0) {
      pairs.push({
        key: part.slice(0, eqIndex).trim(),
        value: part.slice(eqIndex + 1).trim(),
      });
    } else {
      pairs.push({ key: 'raw', value: part });
    }
  }
  return pairs;
}
