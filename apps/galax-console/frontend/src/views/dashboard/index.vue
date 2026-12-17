<template>
  <div class="dashboard-wrapper">
    <!-- 头部：标题与刷新控制 -->
    <div class="dashboard-header">
      <div class="header-title">
        <span class="icon-pulse"></span>
        <h2>运行监控面板</h2>
      </div>
      <div class="header-actions">
        <span v-if="lastUpdateTime" class="update-time">
          上次更新: {{ lastUpdateTime }}
        </span>
        <a-space>
          <a-select v-model:value="refreshInterval" style="width: 120px" size="small">
            <a-select-option :value="0">手动刷新</a-select-option>
            <a-select-option :value="2000">2 秒刷新</a-select-option>
            <a-select-option :value="5000">5 秒刷新</a-select-option>
            <a-select-option :value="10000">10 秒刷新</a-select-option>
          </a-select>
          <a-button type="primary" size="small" :loading="loading" @click="fetchMetrics">
            立即刷新
          </a-button>
        </a-space>
      </div>
    </div>

    <!-- 指标拉取异常提示 -->
    <a-alert
      v-if="errorMessage"
      type="warning"
      show-icon
      :message="errorMessage"
      class="metrics-alert"
    />

    <!-- 第一区：网关业务指标 (一排 4 个卡片) -->
    <GatewayBusinessCards
      :current-qps="currentQps"
      :ws-active-connections="metrics?.wsActiveConnections ?? 0"
      :total-requests-count="totalRequestsCount"
      :success-rate="successRate"
      :success-requests-count="successRequestsCount"
      :failed-requests-count="failedRequestsCount"
      :routes-count="metrics?.routesCount ?? 0"
      :route-match-failures="metrics?.routeMatchFailures ?? 0"
      :config-rebuild-failures="metrics?.configRebuildFailures ?? 0"
    />

    <!-- 第二区：网关系统资源 (一排 3 个卡片) -->
    <ProcessResourceCards
      :cpu-usage="currentCpuUsage"
      :memory-resident-m-b="currentMemoryResidentMB"
      :open-fds="metrics?.openFds ?? 0"
      :max-fds="metrics?.maxFds ?? 0"
    />

    <!-- 第三区：实时趋势曲线 (两个独立折线图左右并排) -->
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
  </div>
</template>

<script lang="ts" setup>
import { useMetricsPolling } from '../../composables/useMetricsPolling';
import GatewayBusinessCards from './components/GatewayBusinessCards.vue';
import ProcessResourceCards from './components/ProcessResourceCards.vue';
import TrendChartCard, { type ChartSeriesDef } from './components/TrendChartCard.vue';

const trafficSeries: ChartSeriesDef[] = [
  {
    key: 'qps',
    label: '实时吞吐量 (QPS)',
    tooltipLabel: '实时吞吐量',
    color: '#1890ff',
    minMax: 5,
    unit: 'req/s',
    decimals: 1,
  },
  { key: 'wsActiveConnections', label: 'WS连接', color: '#722ed1', minMax: 2, unit: '连接' },
];

const resourceSeries: ChartSeriesDef[] = [
  { key: 'cpuUsage', label: 'CPU使用率', color: '#fa8c16', minMax: 10, unit: '%' },
  { key: 'memoryMB', label: '物理内存', color: '#52c41a', minMax: 50, maxScale: 1.1, unit: 'MB' },
];

const {
  loading,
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
} = useMetricsPolling();
</script>

<style scoped>
.dashboard-wrapper {
  padding: 8px 0;
}

.dashboard-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 24px;
  background: var(--color-bg-container);
  padding: 16px 24px;
  border-radius: 12px;
  box-shadow: 0 2px 8px rgba(0, 0, 0, 0.04);
}

.header-title {
  display: flex;
  align-items: center;
  gap: 10px;
}

.header-title h2 {
  margin: 0;
  font-weight: 600;
  font-size: 20px;
  color: var(--color-text-heading);
}

.icon-pulse {
  width: 10px;
  height: 10px;
  background-color: var(--color-primary);
  border-radius: 50%;
  display: inline-block;
  box-shadow: 0 0 0 0 rgba(24, 144, 255, 0.7);
  animation: pulse 1.6s infinite cubic-bezier(0.66, 0, 0, 1);
}

@keyframes pulse {
  0% {
    box-shadow: 0 0 0 0 rgba(24, 144, 255, 0.7);
  }
  70% {
    box-shadow: 0 0 0 8px rgba(24, 144, 255, 0);
  }
  100% {
    box-shadow: 0 0 0 0 rgba(24, 144, 255, 0);
  }
}

.update-time {
  font-size: 13px;
  color: var(--color-text-muted);
  margin-right: 16px;
}

.metrics-alert {
  margin-bottom: 16px;
  border-radius: 8px;
}

.trend-row {
  margin-top: 12px;
  margin-bottom: 20px;
}
</style>
