<template>
  <div>
    <PageHeader
      title="集群节点"
      description="监控已注册网关节点心跳、版本一致性与动态配置代际收敛状态"
    >
      <template #extra>
        <a-radio-group
          v-model:value="autoRefreshMode"
          size="small"
          class="segmented-radio"
          aria-label="自动刷新开关"
        >
          <a-radio-button value="off">手动</a-radio-button>
          <a-radio-button value="10s">10s 刷新</a-radio-button>
        </a-radio-group>
        <RefreshButton :loading="loading" tooltip="立即刷新" @click="fetchOverview" />
      </template>
    </PageHeader>

    <a-row v-if="overview" :gutter="[16, 16]" class="summary-row">
      <a-col :xs="12" :md="6">
        <a-card size="small" class="summary-card">
          <div class="summary-label">在线节点</div>
          <div class="summary-value">
            {{ summary.onlineNodes }} <span class="summary-denom">/ {{ summary.totalNodes }}</span>
          </div>
          <div class="summary-sub">
            {{ summary.offlineNodes > 0 ? `离线 ${summary.offlineNodes} 台` : '全部节点在线' }}
          </div>
        </a-card>
      </a-col>
      <a-col :xs="12" :md="6">
        <a-card size="small" class="summary-card">
          <div class="summary-label">配置已同步</div>
          <div class="summary-value">
            {{ summary.syncedNodes }} <span class="summary-denom">/ {{ summary.onlineNodes }}</span>
          </div>
          <div class="summary-sub" :class="{ 'text-danger': hasSyncIssue }">
            {{ syncSummaryText }}
          </div>
        </a-card>
      </a-col>
      <a-col :xs="12" :md="6">
        <a-card size="small" class="summary-card">
          <div class="summary-label">集群目标修订</div>
          <div class="summary-value mono-value">
            {{ summary.targetRevision != null ? `Rev #${summary.targetRevision}` : '-' }}
          </div>
          <div class="summary-sub">
            采样时间 {{ formatDateTimeSeconds(overview.generatedAt) }}
          </div>
        </a-card>
      </a-col>
      <a-col :xs="12" :md="6">
        <a-card size="small" class="summary-card">
          <div class="summary-label">网关版本状态</div>
          <div class="summary-value mono-value" :class="{ 'text-warning': !summary.versionConsistent }">
            {{ versionHeadline }}
          </div>
          <div class="summary-sub">
            {{ versionSubText }}
          </div>
        </a-card>
      </a-col>
    </a-row>

    <a-alert
      v-if="clusterAlertText"
      :type="summary.failedNodes > 0 || summary.unreachableNodes > 0 ? 'error' : 'warning'"
      show-icon
      :message="clusterAlertText"
      class="cluster-alert"
    />

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchOverview"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent>
        <a-form-item label="关键词">
          <a-input
            v-model:value="filterState.keyword"
            placeholder="节点 ID / 地址 / 版本"
            allow-clear
          />
        </a-form-item>
        <a-form-item label="在线状态">
          <a-select
            v-model:value="filterState.online"
            placeholder="全部状态"
            allow-clear
            :options="NODE_ONLINE_OPTIONS"
          />
        </a-form-item>
        <a-form-item label="同步状态">
          <a-select
            v-model:value="filterState.syncState"
            placeholder="全部收敛状态"
            allow-clear
            :options="NODE_SYNC_STATE_OPTIONS"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <ResourceListShell
      :loading="loading"
      :load-error="loadError"
      :raw-count="nodes.length"
      :count="filteredNodes.length"
      unit="台节点"
      :filters="activeFilters"
      :skeleton-columns="columns.length"
      :skeleton-rows="5"
      @retry="fetchOverview"
      @remove-filter="handleRemoveFilter"
      @clear-filters="handleReset"
    >
      <a-table
        :columns="columns"
        :data-source="filteredNodes"
        :loading="loading"
        row-key="nodeId"
        size="middle"
        table-layout="fixed"
        :pagination="false"
      >
        <template #emptyText>
          <TableEmptyState
            :title="activeFilters.length > 0 ? '未找到匹配的节点' : '暂无已注册网关节点'"
            :description="
              activeFilters.length > 0
                ? '可调整筛选条件后重试。'
                : '启动网关并配置 console.url 与共享 token 后，节点将自动上报心跳并出现在此列表。'
            "
            :action-text="activeFilters.length > 0 ? '重置筛选' : '刷新'"
            @action="activeFilters.length > 0 ? handleReset() : fetchOverview()"
          />
        </template>

        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'nodeId'">
            <div class="node-id-cell">
              <EllipsisText :text="record.nodeId" mono />
              <StatusTag
                v-if="nodeStore.selectedNodeId === record.nodeId"
                tone="primary"
              >
                当前观测
              </StatusTag>
            </div>
          </template>
          <template v-else-if="column.key === 'online'">
            <StatusTag :tone="record.online ? 'success' : 'neutral'" :dot="record.online">
              {{ record.online ? '在线' : '离线' }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'version'">
            <EllipsisText :text="record.version || '-'" mono />
          </template>
          <template v-else-if="column.key === 'syncState'">
            <StatusTag
              :tone="syncStateMeta(record.configSyncState).tone"
              :dot="syncStateMeta(record.configSyncState).dot"
            >
              {{ syncStateMeta(record.configSyncState).label }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'revision'">
            <template v-if="record.configStatus">
              <div class="mono-text">
                Gen {{ record.configStatus.activeGeneration }} / Rev {{ record.configStatus.activeRevision }}
              </div>
              <div
                v-if="
                  record.configStatus.desiredRevision != null &&
                  record.configStatus.desiredRevision !== record.configStatus.activeRevision
                "
                class="revision-sub mono-text"
              >
                目标 Rev {{ record.configStatus.desiredRevision }}
              </div>
            </template>
            <span v-else class="muted-text">-</span>
          </template>
          <template v-else-if="column.key === 'routes'">
            <span class="mono-text">
              {{ record.configStatus ? record.configStatus.activeRoutesCount : '-' }}
            </span>
          </template>
          <template v-else-if="column.key === 'heartbeat'">
            <a-tooltip :title="formatDateTimeSeconds(record.lastHeartbeatAt)">
              <span class="mono-text">{{ formatHeartbeatAge(record.lastHeartbeatAt, nowMs) }}</span>
            </a-tooltip>
          </template>
          <template v-else-if="column.key === 'action'">
            <a-space size="small">
              <a-button type="link" size="small" class="action-link" @click="openDetail(record)">
                详情
              </a-button>
              <a-button
                v-if="record.online && nodeStore.selectedNodeId !== record.nodeId"
                type="link"
                size="small"
                class="action-link"
                @click="selectObservedNode(record)"
              >
                设为观测
              </a-button>
            </a-space>
          </template>
        </template>
      </a-table>
    </ResourceListShell>

    <ClusterNodeDetailDrawer
      :open="detailOpen"
      :node="selectedNode"
      :now-ms="nowMs"
      @close="detailOpen = false"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { nodeApi } from '../../api/console';
import { useNodeStore } from '../../stores/node';
import type {
  ClusterNodeFilterState,
  ClusterNodeOverviewItem,
  ClusterNodesOverview,
  ClusterNodesSummary,
} from '../../types/console';
import {
  NODE_ONLINE_OPTIONS,
  NODE_SYNC_STATE_OPTIONS,
  filterClusterNodes,
  formatHeartbeatAge,
  syncStateMeta,
} from '../../utils/clusterNodes';
import { formatDateTimeSeconds } from '../../utils/dateFormat';
import { getErrorMessage } from '../../utils/request';
import EllipsisText from '../../components/EllipsisText.vue';
import FilterBar from '../../components/FilterBar.vue';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import ResourceListShell, { type ActiveFilterChip } from '../../components/ResourceListShell.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import ClusterNodeDetailDrawer from './components/ClusterNodeDetailDrawer.vue';

const EMPTY_SUMMARY: ClusterNodesSummary = {
  totalNodes: 0,
  onlineNodes: 0,
  offlineNodes: 0,
  syncedNodes: 0,
  pendingNodes: 0,
  laggingNodes: 0,
  failedNodes: 0,
  unreachableNodes: 0,
  targetRevision: null,
  versionConsistent: true,
  uniqueVersions: [],
};

const nodeStore = useNodeStore();
const loading = ref(false);
const loadError = ref('');
const overview = ref<ClusterNodesOverview | null>(null);
const autoRefreshMode = ref<'off' | '10s'>('10s');
const nowMs = ref(Date.now());
const detailOpen = ref(false);
const selectedNodeIdForDrawer = ref<string | null>(null);
let pollTimer: ReturnType<typeof setInterval> | null = null;
let clockTimer: ReturnType<typeof setInterval> | null = null;
let inFlight = false;

const filterState = reactive<ClusterNodeFilterState>({
  keyword: '',
  online: undefined,
  syncState: undefined,
});

const columns = [
  { title: '节点标识', key: 'nodeId', width: 220 },
  { title: '在线状态', key: 'online', width: 96 },
  { title: '网关版本', key: 'version', width: 100 },
  { title: '配置同步状态', key: 'syncState', width: 120 },
  { title: '代际 / 修订', key: 'revision', width: 150 },
  { title: '路由数', key: 'routes', width: 84 },
  { title: '最近心跳', key: 'heartbeat', width: 110 },
  { title: '操作', key: 'action', width: 140 },
];

const summary = computed<ClusterNodesSummary>(() => overview.value?.summary ?? EMPTY_SUMMARY);
const nodes = computed<ClusterNodeOverviewItem[]>(() => overview.value?.nodes ?? []);
const filteredNodes = computed(() => filterClusterNodes(nodes.value, filterState));

const selectedNode = computed(() => {
  if (!selectedNodeIdForDrawer.value) {
    return null;
  }
  return nodes.value.find((item) => item.nodeId === selectedNodeIdForDrawer.value) ?? null;
});

const hasSyncIssue = computed(
  () =>
    summary.value.failedNodes > 0 ||
    summary.value.laggingNodes > 0 ||
    summary.value.unreachableNodes > 0
);

const syncSummaryText = computed(() => {
  const parts: string[] = [];
  if (summary.value.failedNodes > 0) parts.push(`失败 ${summary.value.failedNodes}`);
  if (summary.value.unreachableNodes > 0) parts.push(`不可达 ${summary.value.unreachableNodes}`);
  if (summary.value.laggingNodes > 0) parts.push(`滞后 ${summary.value.laggingNodes}`);
  if (summary.value.pendingNodes > 0) parts.push(`同步中 ${summary.value.pendingNodes}`);
  return parts.length > 0 ? parts.join(' / ') : '在线节点均已收敛';
});

const versionHeadline = computed(() => {
  const versions = summary.value.uniqueVersions;
  if (versions.length === 0) return '-';
  if (versions.length === 1) return versions[0];
  return `${versions.length} 个版本`;
});

const versionSubText = computed(() => {
  const versions = summary.value.uniqueVersions;
  if (versions.length === 0) return '暂无版本信息';
  if (versions.length === 1) return '集群版本一致';
  return versions.join(', ');
});

const clusterAlertText = computed(() => {
  const warnings: string[] = [];
  if (summary.value.failedNodes > 0) {
    warnings.push(`${summary.value.failedNodes} 台节点配置发布失败`);
  }
  if (summary.value.unreachableNodes > 0) {
    warnings.push(`${summary.value.unreachableNodes} 台节点观测端口不可达`);
  }
  if (summary.value.laggingNodes > 0) {
    warnings.push(`${summary.value.laggingNodes} 台节点配置修订滞后`);
  }
  if (!summary.value.versionConsistent) {
    warnings.push(`检测到多版本混部（${summary.value.uniqueVersions.join(', ')}）`);
  }
  return warnings.join('；');
});

const activeFilters = computed<ActiveFilterChip[]>(() => {
  const chips: ActiveFilterChip[] = [];
  if (filterState.keyword.trim()) {
    chips.push({ id: 'keyword', label: '关键词', value: filterState.keyword.trim() });
  }
  if (filterState.online) {
    const label =
      NODE_ONLINE_OPTIONS.find((item) => item.value === filterState.online)?.label ??
      filterState.online;
    chips.push({ id: 'online', label: '在线状态', value: label });
  }
  if (filterState.syncState) {
    const label = syncStateMeta(filterState.syncState).label;
    chips.push({ id: 'syncState', label: '同步状态', value: label });
  }
  return chips;
});

async function fetchOverview(): Promise<void> {
  if (inFlight) {
    return;
  }
  inFlight = true;
  loading.value = true;
  loadError.value = '';
  try {
    overview.value = await nodeApi.overview();
    nowMs.value = Date.now();
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载集群节点概览失败');
  } finally {
    loading.value = false;
    inFlight = false;
  }
}

function handleRemoveFilter(id: string): void {
  if (id === 'keyword') filterState.keyword = '';
  if (id === 'online') filterState.online = undefined;
  if (id === 'syncState') filterState.syncState = undefined;
}

function handleReset(): void {
  filterState.keyword = '';
  filterState.online = undefined;
  filterState.syncState = undefined;
}

function openDetail(node: ClusterNodeOverviewItem): void {
  selectedNodeIdForDrawer.value = node.nodeId;
  detailOpen.value = true;
}

async function selectObservedNode(node: ClusterNodeOverviewItem): Promise<void> {
  nodeStore.setSelected(node.nodeId);
  await nodeStore.fetchNodes();
  message.success(`已切换当前观测节点为 ${node.nodeId}`);
}

onMounted(() => {
  void fetchOverview();
  pollTimer = setInterval(() => {
    if (!document.hidden && autoRefreshMode.value === '10s') {
      void fetchOverview();
    }
  }, 10_000);
  clockTimer = setInterval(() => {
    if (!document.hidden) {
      nowMs.value = Date.now();
    }
  }, 1000);
});

onUnmounted(() => {
  if (pollTimer) clearInterval(pollTimer);
  if (clockTimer) clearInterval(clockTimer);
});
</script>

<style scoped>
.summary-row {
  margin-bottom: var(--space-3);
}

.summary-card {
  border-radius: var(--radius-xl);
}

.summary-label {
  font-size: var(--font-size-xs);
  color: var(--color-text-secondary);
}

.summary-value {
  margin-top: var(--space-1);
  font-size: 22px;
  font-weight: 600;
  line-height: 1.3;
  color: var(--color-text-primary);
}

.summary-denom {
  font-size: var(--font-size-sm);
  font-weight: 400;
  color: var(--color-text-tertiary);
}

.summary-sub {
  margin-top: var(--space-1);
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.mono-value,
.mono-text {
  font-family: var(--font-mono);
}

.text-danger {
  color: var(--color-danger-text);
}

.text-warning {
  color: var(--color-warning-text);
}

.cluster-alert {
  margin-bottom: var(--space-3);
}

.node-id-cell {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  min-width: 0;
}

.revision-sub {
  font-size: var(--font-size-xs);
  color: var(--color-warning-text);
}

.muted-text {
  color: var(--color-text-tertiary);
}
</style>
