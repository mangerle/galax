<template>
  <div class="metrics-panel">
    <div class="metrics-grid core-grid" aria-label="核心状态">
      <div class="metric-cell">
        <StatCard
          label="吞吐量（QPS）"
          :value="qpsValue"
          unit="req/s"
          :tooltip="qpsTooltip"
          :sparkline-values="sparklines.qps"
          sparkline-color="var(--color-chart-1)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          :label="`${windowLabel}错误率`"
          :value="errorValue"
          :unit="errorValue === '—' ? '' : '%'"
          :status="errorStatus"
          :tooltip="errorTooltip"
          :sparkline-values="sparklines.errorRate"
          sparkline-color="var(--color-chart-3)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          :label="`${windowLabel}平均耗时`"
          :value="latencyParts.value"
          :unit="latencyParts.unit"
          tooltip="窗口内由请求耗时直方图增量计算的加权平均耗时（总耗时 / 请求数），不含 WebSocket。"
          :sparkline-values="sparklines.avgLatencyMs"
          sparkline-color="var(--color-chart-2)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          label="当前并发"
          :value="concurrencyValue"
          unit="请求"
          tooltip="当前正在处理中的请求数（在途请求，瞬时值）。"
          :sparkline-values="sparklines.activeRequests"
          sparkline-color="var(--color-chart-4)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          label="WS 活跃连接"
          :value="wsConnectionsValue"
          unit="连接"
          tooltip="当前已升级并保持活跃的 WebSocket 连接数（瞬时值）。"
          :sparkline-values="sparklines.wsActiveConnections"
          sparkline-color="var(--color-chart-2)"
        />
      </div>
    </div>

    <div class="metrics-divider" aria-hidden="true"></div>

    <div class="metrics-grid detail-grid" aria-label="请求统计与资源水位">
      <div class="metric-cell">
        <StatCard
          label="请求统计"
          :value="requestStatsValue"
          unit="次"
          tooltip="网关启动以来累计处理的请求总数（含所有状态码）；失败 = 4xx + 5xx。"
          :secondary="requestStatsSecondary"
          secondary-side
          :sparkline-values="sparklines.cumulativeRequests"
          sparkline-color="var(--color-chart-1)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          :label="cpuLabel"
          :value="cpuValue"
          unit="%"
          :status="cpuStatus"
          :tooltip="cpuTooltip"
          :secondary="cpuSecondary"
          secondary-side
          :sparkline-values="hasCpuCapacity ? sparklines.cpuPercent : []"
          sparkline-color="var(--color-chart-3)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          label="物理内存"
          :value="memoryParts.value"
          :unit="memoryParts.unit"
          :status="memoryStatus"
          tooltip="进程常驻物理内存（RSS）及其占宿主机总物理内存比例；集群聚合时按各节点容量加权计算。阈值：≥80% 提醒，≥95% 告警。"
          :secondary="memorySecondary"
          secondary-side
          :sparkline-values="hasMemoryCapacity ? sparklines.memoryPercent : []"
          sparkline-color="var(--color-chart-4)"
        />
      </div>

      <div class="metric-cell">
        <StatCard
          label="文件描述符"
          :value="fdValue"
          :unit="fdUnit"
          :status="fdStatus"
          tooltip="进程打开的文件描述符数量占上限比例；集群聚合时按各节点上限加权计算。阈值：≥80% 提醒，≥95% 告警。"
          :secondary="fdSecondary"
          secondary-side
          :sparkline-values="hasFdLimit ? sparklines.fdPercent : []"
          sparkline-color="var(--color-chart-2)"
        />
      </div>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import StatCard, { type StatSecondaryItem, type StatStatus } from './StatCard.vue';
import {
  formatCount,
  formatLatencyMs,
  formatMemoryParts,
  formatMemorySize,
  formatPercentNumber,
  formatUsagePercent,
} from '../../../utils/metricsMath';
import {
  resolveErrorStatus,
  resolveUtilizationStatus,
  type MetricsChartPoint,
  type MetricsCurrentState,
  type MetricsWindowSummary,
} from '../../../utils/metricsSnapshot';

const props = defineProps<{
  current: MetricsCurrentState;
  summary: MetricsWindowSummary;
  windowLabel: string;
  history: MetricsChartPoint[];
}>();

// 单次遍历提取全部迷你趋势线序列，避免每次轮询重复遍历 9 遍历史数组。
const sparklines = computed(() => {
  const len = props.history.length;
  const qps = new Array<number>(len);
  const errorRate = new Array<number>(len);
  const avgLatencyMs = new Array<number>(len);
  const activeRequests = new Array<number>(len);
  const wsActiveConnections = new Array<number>(len);
  const cumulativeRequests = new Array<number>(len);
  const cpuPercent = new Array<number>(len);
  const memoryPercent = new Array<number>(len);
  const fdPercent = new Array<number>(len);
  for (let i = 0; i < len; i += 1) {
    const point = props.history[i];
    qps[i] = point.qps;
    errorRate[i] = point.errorRate;
    avgLatencyMs[i] = point.avgLatencyMs;
    activeRequests[i] = point.activeRequests;
    wsActiveConnections[i] = point.wsActiveConnections;
    cumulativeRequests[i] = point.cumulativeRequests;
    cpuPercent[i] = point.cpuPercent;
    memoryPercent[i] = point.memoryPercent;
    fdPercent[i] = point.fdPercent;
  }
  return {
    qps,
    errorRate,
    avgLatencyMs,
    activeRequests,
    wsActiveConnections,
    cumulativeRequests,
    cpuPercent,
    memoryPercent,
    fdPercent,
  };
});

const qpsValue = computed(() => props.current.qps.toFixed(1));
const qpsTooltip =
  '实时吞吐量按最近一次采样间隔归一化，单位为每秒请求数；首次采样仅建立基线。';

const errorValue = computed(() => formatPercentNumber(props.summary.errorRatePercent));
const errorStatus = computed<StatStatus>(() =>
  resolveErrorStatus(props.summary.serverErrorRatePercent)
);
const errorTooltip =
  '错误率为统计窗口内 4xx 与 5xx 请求占总请求比例；状态按窗口内 5xx 占比判定：≥1% 提醒，≥5% 告警，4xx 仅作中性展示。';

const cumulativeRequestTotal = computed(() => {
  const counts = props.current.cumulativeRequestCounts;
  return counts.success + counts.clientError + counts.serverError + counts.other;
});
const requestStatsValue = computed(() => formatCount(cumulativeRequestTotal.value));
const requestStatsSecondary = computed<StatSecondaryItem[]>(() => {
  const counts = props.current.cumulativeRequestCounts;
  const failed = counts.clientError + counts.serverError;
  const items: StatSecondaryItem[] = [
    { label: '失败', value: `${formatCount(failed)} 次`, alert: failed > 0 },
    { label: '4xx', value: `${formatCount(counts.clientError)} 次` },
    {
      label: '5xx',
      value: `${formatCount(counts.serverError)} 次`,
      alert: counts.serverError > 0,
    },
  ];
  if (counts.other > 0) {
    items.push({ label: '其他', value: `${formatCount(counts.other)} 次` });
  }
  return items;
});

const latencyParts = computed(() => formatLatencyMs(props.summary.avgLatencyMs));
const concurrencyValue = computed(() => formatCount(props.current.activeRequests));
const wsConnectionsValue = computed(() => formatCount(props.current.wsActiveConnections));

function formatUsedCores(usagePercent: number): string {
  const cores = usagePercent / 100;
  if (!Number.isFinite(cores) || cores <= 0) {
    return '0';
  }
  if (cores < 0.01) {
    return cores.toFixed(3);
  }
  if (cores < 1) {
    return String(Number(cores.toFixed(2)));
  }
  return String(Number(cores.toFixed(1)));
}

const hasCpuCapacity = computed(() => props.current.cpuCores > 0);
const cpuLabel = computed(() =>
  hasCpuCapacity.value ? 'CPU 整机占比' : '进程 CPU 使用率'
);
const cpuValue = computed(() =>
  hasCpuCapacity.value
    ? formatPercentNumber(props.current.cpuOverallPercent)
    : props.current.cpuPerCorePercent.toFixed(1)
);
const cpuStatus = computed<StatStatus>(() =>
  hasCpuCapacity.value
    ? resolveUtilizationStatus(props.current.cpuOverallPercent, 75, 90)
    : 'normal'
);
const cpuSecondary = computed<StatSecondaryItem[]>(() =>
  hasCpuCapacity.value
    ? [
        {
          label: '已用核数',
          value: `${formatUsedCores(props.current.cpuPerCorePercent)} / ${formatCount(props.current.cpuCores)} 核`,
        },
      ]
    : [{ label: '核数', value: '未上报' }]
);
const cpuTooltip = computed(() =>
  hasCpuCapacity.value
    ? `主值为整机占比（进程单核 CPU 使用率 ${props.current.cpuPerCorePercent.toFixed(1)}% / 总核数 ${props.current.cpuCores}）；已用核数 = 进程单核使用率 / 100。阈值：≥75% 提醒，≥90% 告警。`
    : '当前节点未上报 CPU 核数，主值按单核基准展示，不参与整机阈值判定。'
);

const memoryParts = computed(() => formatMemoryParts(props.current.memoryBytes));
const memoryStatus = computed<StatStatus>(() =>
  resolveUtilizationStatus(props.current.memoryPercent, 80, 95)
);
const hasMemoryCapacity = computed(() => props.current.memoryPercent !== null);
const memorySecondary = computed<StatSecondaryItem[]>(() => {
  const percent = props.current.memoryPercent;
  if (percent === null) {
    return [{ label: '宿主总内存', value: '未上报' }];
  }
  const items: StatSecondaryItem[] = [
    { label: '占宿主', value: formatUsagePercent(percent) },
  ];
  const totalText = formatMemorySize(props.current.systemMemoryTotalBytes);
  if (totalText) {
    items.push({ label: '总内存', value: totalText });
  }
  return items;
});

const hasFdLimit = computed(
  () => props.current.maxFds > 0 && props.current.fdUsagePercent !== null
);
const fdValue = computed(() =>
  hasFdLimit.value
    ? formatPercentNumber(props.current.fdUsagePercent)
    : formatCount(props.current.openFds)
);
const fdUnit = computed(() => (hasFdLimit.value ? '%' : '个'));
const fdStatus = computed<StatStatus>(() =>
  hasFdLimit.value
    ? resolveUtilizationStatus(props.current.fdUsagePercent, 80, 95)
    : 'normal'
);
const fdSecondary = computed<StatSecondaryItem[]>(() =>
  hasFdLimit.value
    ? [
        {
          label: '已用 / 上限',
          value: `${formatCount(props.current.openFds)} / ${formatCount(props.current.maxFds)}`,
        },
      ]
    : [{ label: '上限', value: '未上报' }]
);
</script>

<style scoped>
.metrics-panel {
  padding: var(--space-3) var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.metrics-grid {
  display: grid;
  gap: var(--space-3) 0;
}

.core-grid {
  grid-template-columns: repeat(5, minmax(0, 1fr));
}

.detail-grid {
  grid-template-columns: repeat(4, minmax(0, 1fr));
}

.metric-cell {
  display: flex;
  min-width: 0;
  padding: 0 var(--space-3);
  border-left: 1px solid var(--color-border);
}

.metric-cell > * {
  flex: 1;
  min-width: 0;
}

.metric-cell:first-child {
  padding-left: 0;
  border-left: none;
}

.metric-cell:last-child {
  padding-right: 0;
}

.metrics-divider {
  height: 1px;
  margin: var(--space-3) 0;
  background: var(--color-border);
}

@media (max-width: 1100px) {
  .core-grid {
    grid-template-columns: repeat(3, minmax(0, 1fr));
  }

  .core-grid .metric-cell:nth-child(3n + 1) {
    padding-left: 0;
    border-left: none;
  }

  .core-grid .metric-cell:nth-child(3n) {
    padding-right: 0;
  }

  .core-grid .metric-cell:nth-child(n + 4) {
    padding-top: var(--space-3);
    border-top: 1px solid var(--color-border);
  }
}

@media (max-width: 900px) {
  .detail-grid {
    grid-template-columns: 1fr;
  }

  .detail-grid .metric-cell {
    padding: var(--space-3) 0 0;
    border-top: 1px solid var(--color-border);
    border-left: none;
  }

  .detail-grid .metric-cell:first-child {
    padding-top: 0;
    border-top: none;
  }
}

@media (max-width: 640px) {
  .metrics-panel {
    padding: var(--space-3) var(--space-4);
  }

  .core-grid,
  .detail-grid {
    grid-template-columns: 1fr;
  }

  .core-grid .metric-cell,
  .detail-grid .metric-cell {
    padding: var(--space-3) 0 0;
    border-top: 1px solid var(--color-border);
    border-right: none;
    border-left: none;
  }

  .core-grid .metric-cell:first-child,
  .detail-grid .metric-cell:first-child {
    padding-top: 0;
    border-top: none;
  }
}
</style>
