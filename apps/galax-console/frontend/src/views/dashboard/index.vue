<template>
  <div class="dashboard-page">
    <PageHeader title="监控面板" description="网关实时吞吐、请求质量与进程资源趋势">
      <template #extra>
        <span v-if="lastUpdateTime" class="update-time">上次更新：{{ lastUpdateTime }}</span>
        <a-select
          v-model:value="refreshInterval"
          class="refresh-select"
          size="small"
          aria-label="自动刷新间隔"
        >
          <a-select-option :value="0">手动刷新</a-select-option>
          <a-select-option :value="5000">5 秒刷新</a-select-option>
          <a-select-option :value="10000">10 秒刷新</a-select-option>
          <a-select-option :value="30000">30 秒刷新</a-select-option>
        </a-select>
        <a-button
          :disabled="refreshInterval === 0"
          :aria-pressed="paused"
          @click="togglePause"
        >
          {{ paused ? '继续刷新' : '暂停刷新' }}
        </a-button>
        <a-button type="primary" :loading="refreshing" @click="refreshNow">立即刷新</a-button>
      </template>
    </PageHeader>

    <NoOnlineNodeState
      v-if="noOnlineNode"
      description="启动数据面网关并配置 console.url 指向本控制台后，节点会自动注册并开始采集实时指标。"
      @retry="refreshNow"
    />

    <DashboardSkeleton v-else-if="showSkeleton" />

    <template v-else>
      <a-alert
        v-if="errorMessage"
        type="warning"
        show-icon
        :message="errorMessage"
        class="metrics-alert"
      />

      <MetricsOverview
        :current-qps="currentQps"
        :ws-active-connections="metrics?.wsActiveConnections ?? 0"
        :total-requests-count="totalRequestsCount"
        :success-rate="successRate"
        :success-requests-count="successRequestsCount"
        :failed-requests-count="failedRequestsCount"
        :routes-count="metrics?.routesCount ?? 0"
        :route-match-failures="metrics?.routeMatchFailures ?? 0"
        :config-rebuild-failures="metrics?.configRebuildFailures ?? 0"
        :cpu-usage="currentCpuUsage"
        :memory-resident-m-b="currentMemoryResidentMB"
        :open-fds="metrics?.openFds ?? 0"
        :max-fds="metrics?.maxFds ?? 0"
      />

      <div class="trend-heading">
        <h3 class="trend-heading-title">实时趋势</h3>
        <span class="trend-heading-subtitle">点击图例可隐藏或显示对应曲线</span>
      </div>
      <a-row :gutter="[16, 16]" class="trend-row">
        <a-col :xs="24" :lg="12">
          <TrendChartCard
            id-prefix="traffic"
            title="实时吞吐量与连接趋势"
            loading-tip="正在收集流量监控指标..."
            :points="historyData"
            :max-points="maxPoints"
            :series="trafficSeries"
          />
        </a-col>
        <a-col :xs="24" :lg="12">
          <TrendChartCard
            id-prefix="resource"
            title="实时系统资源趋势"
            loading-tip="正在收集系统资源指标..."
            :points="historyData"
            :max-points="maxPoints"
            :series="resourceSeries"
          />
        </a-col>
      </a-row>
    </template>
  </div>
</template>

<script lang="ts" setup>
import { computed, watch } from 'vue';
import PageHeader from '../../components/PageHeader.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import { useMetricsPolling } from '../../composables/useMetricsPolling';
import { useNodeChangeRefresh } from '../../composables/useNodeChangeRefresh';
import { useConfigStatusStore } from '../../stores/configStatus';
import { useNodeStore } from '../../stores/node';
import DashboardSkeleton from './components/DashboardSkeleton.vue';
import MetricsOverview from './components/MetricsOverview.vue';
import TrendChartCard, { type ChartSeriesDef } from './components/TrendChartCard.vue';

const trafficSeries: ChartSeriesDef[] = [
  {
    key: 'qps',
    label: '实时吞吐量 (QPS)',
    tooltipLabel: '实时吞吐量',
    color: 'var(--color-chart-1)',
    minMax: 5,
    unit: 'req/s',
    decimals: 1,
  },
  {
    key: 'wsActiveConnections',
    label: 'WS 连接',
    color: 'var(--color-chart-2)',
    minMax: 2,
    unit: '连接',
  },
];

const resourceSeries: ChartSeriesDef[] = [
  {
    key: 'cpuUsage',
    label: 'CPU 使用率',
    color: 'var(--color-chart-3)',
    minMax: 10,
    unit: '%',
  },
  {
    key: 'memoryMB',
    label: '物理内存',
    color: 'var(--color-chart-4)',
    minMax: 50,
    maxScale: 1.1,
    unit: 'MB',
  },
];

const configStatusStore = useConfigStatusStore();
const nodeStore = useNodeStore();

const {
  loading,
  refreshing,
  noOnlineNode,
  paused,
  metrics,
  lastUpdateTime,
  refreshInterval,
  errorMessage,
  historyData,
  maxPoints,
  currentQps,
  totalRequestsCount,
  successRequestsCount,
  failedRequestsCount,
  successRate,
  currentCpuUsage,
  currentMemoryResidentMB,
  fetchMetrics,
  refreshNow,
  togglePause,
} = useMetricsPolling({ initialInterval: 5000 });

const showSkeleton = computed(() => loading.value && !metrics.value);

useNodeChangeRefresh(() => fetchMetrics());

// 节点恢复上线后同步刷新顶部配置状态与节点选择器，避免页面已恢复但头部仍停留在空态
watch(noOnlineNode, (next, previous) => {
  if (previous && !next) {
    void configStatusStore.refresh();
    void nodeStore.fetchNodes();
  }
});
</script>

<style scoped>
.dashboard-page {
  padding-bottom: var(--space-4);
}

.update-time {
  margin-right: var(--space-1);
  font-size: var(--font-size-sm);
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

.refresh-select {
  width: 120px;
}

.metrics-alert {
  margin-bottom: var(--space-4);
}

.trend-heading {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  flex-wrap: wrap;
  margin: var(--space-5) 0 var(--space-3);
}

.trend-heading-title {
  margin: 0;
  font-size: var(--font-size-base);
  font-weight: 600;
  color: var(--color-text-heading);
}

.trend-heading-subtitle {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.trend-row {
  margin-bottom: var(--space-5);
}

@media (max-width: 768px) {
  .update-time {
    display: none;
  }
}
</style>
