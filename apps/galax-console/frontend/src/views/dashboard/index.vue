<template>
  <div class="dashboard-page">
    <PageHeader title="监控面板">
      <template #extra>
        <span class="refresh-status">{{ refreshStatusText }}</span>
        <a-radio-group
          v-model:value="refreshInterval"
          class="refresh-segment segmented-radio"
          size="small"
          aria-label="自动刷新间隔"
        >
          <a-radio-button :value="5000">5s</a-radio-button>
          <a-radio-button :value="10000">10s</a-radio-button>
          <a-radio-button :value="30000">30s</a-radio-button>
        </a-radio-group>
        <ActionIconButton
          :icon="paused ? CaretRightOutlined : PauseOutlined"
          :tooltip="paused ? '恢复自动刷新' : '暂停自动刷新'"
          :aria-pressed="paused"
          @click="togglePause"
        />
        <RefreshButton :loading="refreshing" tooltip="立即刷新" @click="refreshNow" />
      </template>
    </PageHeader>

    <NoOnlineNodeState
      v-if="noOnlineNode"
      description="启动数据面网关并配置 console.url 指向本控制台后，节点会自动注册并开始采集实时指标。"
      :loading="refreshing"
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
        :current="current"
        :summary="windowSummary"
        :window-label="windowLabel"
        :history="historyData"
      />

      <a-row :gutter="[16, 16]" class="trend-row">
        <a-col :xs="24" :lg="12">
          <TrendChartCard
            id-prefix="traffic"
            title="吞吐量趋势"
            loading-tip="正在收集流量监控指标..."
            :points="historyData"
            :window-ms="METRICS_WINDOW_MS"
            :series="trafficSeries"
            :axis-min-max="5"
            :synced-hover-index="syncedHoverIndex"
            @hover-change="syncedHoverIndex = $event"
          />
        </a-col>
        <a-col :xs="24" :lg="12">
          <TrendChartCard
            id-prefix="resource"
            title="资源水位趋势"
            loading-tip="正在收集系统资源指标..."
            empty-title="暂无可绘制的资源指标"
            empty-subtitle="当前节点未上报 CPU 核数、总内存或 FD 上限"
            :points="historyData"
            :window-ms="METRICS_WINDOW_MS"
            :series="resourceSeries"
            :axis-max="100"
            axis-unit="%"
            :synced-hover-index="syncedHoverIndex"
            @hover-change="syncedHoverIndex = $event"
          />
        </a-col>
      </a-row>

      <AnomalyPanel
        class="anomaly-section"
        :current="current"
        :summary="windowSummary"
        :window-label="windowLabel"
      />
    </template>
  </div>
</template>

<script lang="ts" setup>
import { computed, ref, watch } from 'vue';
import { CaretRightOutlined, PauseOutlined } from '@ant-design/icons-vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import { useMetricsPolling } from '../../composables/useMetricsPolling';
import { useNodeChangeRefresh } from '../../composables/useNodeChangeRefresh';
import { useConfigStatusStore } from '../../stores/configStatus';
import { useNodeStore } from '../../stores/node';
import { METRICS_WINDOW_MS } from '../../utils/metricsSnapshot';
import AnomalyPanel from './components/AnomalyPanel.vue';
import DashboardSkeleton from './components/DashboardSkeleton.vue';
import MetricsOverview from './components/MetricsOverview.vue';
import TrendChartCard, { type ChartSeriesDef } from './components/TrendChartCard.vue';

const trafficSeries: ChartSeriesDef[] = [
  {
    key: 'qps',
    label: '吞吐量',
    tooltipLabel: '吞吐量',
    color: 'var(--color-chart-1)',
    unit: 'req/s',
    decimals: 1,
  },
];

const configStatusStore = useConfigStatusStore();
const nodeStore = useNodeStore();
const syncedHoverIndex = ref<number | null>(null);

const {
  loading,
  refreshing,
  noOnlineNode,
  paused,
  hasData,
  lastUpdateTime,
  refreshInterval,
  errorMessage,
  historyData,
  windowSummary,
  windowLabel,
  current,
  refreshNow,
  togglePause,
  reloadForNodeChange,
} = useMetricsPolling({ initialInterval: 5000 });

const showSkeleton = computed(() => loading.value && !hasData.value);

const refreshStatusText = computed(() => {
  const mode = paused.value ? '已暂停' : `自动刷新 · ${refreshInterval.value / 1000}s`;
  return lastUpdateTime.value ? `${mode} · 上次更新 ${lastUpdateTime.value}` : mode;
});

// 资源趋势的三条曲线统一使用百分比量纲；节点未上报对应容量时隐藏该序列
const resourceSeries = computed<ChartSeriesDef[]>(() => {
  const series: ChartSeriesDef[] = [];
  if (current.value.cpuCores > 0) {
    series.push({
      key: 'cpuPercent',
      label: 'CPU 整机占比',
      tooltipLabel: 'CPU 整机占比',
      color: 'var(--color-chart-3)',
      unit: '%',
      decimals: 1,
    });
  }
  if (current.value.systemMemoryTotalBytes > 0) {
    series.push({
      key: 'memoryPercent',
      label: '内存占宿主',
      tooltipLabel: '内存占宿主',
      color: 'var(--color-chart-4)',
      unit: '%',
      decimals: 1,
    });
  }
  if (current.value.maxFds > 0) {
    series.push({
      key: 'fdPercent',
      label: 'FD 使用率',
      tooltipLabel: 'FD 使用率',
      color: 'var(--color-chart-2)',
      unit: '%',
      decimals: 1,
    });
  }
  return series;
});

useNodeChangeRefresh(() => reloadForNodeChange());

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
  max-width: 1760px;
  margin: 0 auto;
}

.refresh-status {
  margin-right: var(--space-1);
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
  font-variant-numeric: tabular-nums;
}

.refresh-segment :deep(.ant-radio-button-wrapper) {
  height: 26px;
  padding-inline: 10px;
  font-size: var(--font-size-xs);
  line-height: 24px;
}

.metrics-alert {
  margin-bottom: var(--space-4);
}

.trend-row {
  margin-top: var(--space-4);
}

.anomaly-section {
  margin-top: var(--space-4);
}

@media (max-width: 768px) {
  .refresh-status {
    display: none;
  }
}
</style>
