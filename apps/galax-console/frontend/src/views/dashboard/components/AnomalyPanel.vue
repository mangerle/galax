<template>
  <section class="anomaly-panel" :class="{ 'is-clean': !hasAnyAnomaly }" aria-label="异常分布">
    <header class="panel-head">
      <div class="panel-head-main">
        <h3 class="panel-title">异常分布</h3>
        <span class="panel-subtitle">{{ windowLabel }}</span>
      </div>
      <div class="panel-head-meta">
        <span class="health-status" :class="`is-${healthTone}`">
          <span class="health-dot" aria-hidden="true"></span>
          {{ healthText }}
        </span>
        <span class="meta-text">生效路由 {{ formatCount(current.routesCount) }} 条</span>
      </div>
    </header>

    <template v-if="hasAnyAnomaly">
      <!-- 堆叠占比条：直观呈现窗口内各类异常的构成比例 -->
      <div v-if="totalWindowAnomalies > 0" class="distribution-section">
        <div
          class="stacked-bar"
          role="img"
          :aria-label="`异常构成分布，共 ${formatCount(totalWindowAnomalies)} 次`"
        >
          <span
            v-for="seg in distributionSegments"
            :key="seg.key"
            class="bar-segment"
            :class="`tone-${seg.tone}`"
            :style="{ width: `${seg.percent}%` }"
            :title="`${seg.label}：${formatCount(seg.count)} 次（${seg.percentText}）`"
          ></span>
        </div>
        <div class="distribution-legend">
          <span v-for="seg in distributionSegments" :key="seg.key" class="legend-chip">
            <span class="legend-dot" :class="`tone-${seg.tone}`" aria-hidden="true"></span>
            <span class="legend-name">{{ seg.label }}</span>
            <strong class="legend-stat">{{ formatCount(seg.count) }} 次</strong>
            <span class="legend-pct">{{ seg.percentText }}</span>
          </span>
        </div>
      </div>

      <!-- 三张结构对称的内嵌子卡片 -->
      <div class="anomaly-grid">
        <!-- 1. 上游错误 -->
        <div class="anomaly-card" :class="{ 'is-empty': summary.upstreamErrorTotal === 0 }">
          <div class="card-head">
            <span class="card-title">
              <span
                class="card-dot"
                :class="summary.upstreamErrorTotal > 0 ? 'tone-danger' : 'tone-muted'"
                aria-hidden="true"
              ></span>
              上游错误
            </span>
            <span
              class="card-total"
              :class="{ 'is-danger': summary.upstreamErrorTotal > 0 }"
            >
              {{ formatCount(summary.upstreamErrorTotal) }} 次
            </span>
          </div>

          <ul v-if="summary.upstreamErrors.length > 0" class="anomaly-list">
            <li v-for="item in summary.upstreamErrors" :key="item.type" class="anomaly-item">
              <div class="item-head">
                <span class="item-label" :title="item.label">{{ item.label }}</span>
                <span class="item-metrics">
                  <span class="item-count is-danger">{{ formatCount(item.value) }} 次</span>
                  <span class="item-pct">{{ formatRatio(item.value, totalWindowAnomalies) }}</span>
                </span>
              </div>
              <div class="item-bar-track" aria-hidden="true">
                <span
                  class="item-bar-fill tone-danger"
                  :style="{ width: `${calcRatioPercent(item.value, totalWindowAnomalies)}%` }"
                ></span>
              </div>
            </li>
          </ul>
          <p v-else class="empty-text">窗口内无上游错误</p>
        </div>

        <!-- 2. 插件短路 -->
        <div class="anomaly-card" :class="{ 'is-empty': summary.shortCircuitTotal === 0 }">
          <div class="card-head">
            <span class="card-title">
              <span
                class="card-dot"
                :class="summary.shortCircuitTotal > 0 ? 'tone-warning' : 'tone-muted'"
                aria-hidden="true"
              ></span>
              插件短路
            </span>
            <span
              class="card-total"
              :class="{ 'is-warning': summary.shortCircuitTotal > 0 }"
            >
              {{ formatCount(summary.shortCircuitTotal) }} 次
            </span>
          </div>

          <ul v-if="topShortCircuits.length > 0" class="anomaly-list">
            <li v-for="item in topShortCircuits" :key="item.plugin" class="anomaly-item">
              <div class="item-head">
                <span class="item-label mono-text" :title="item.plugin">{{ item.plugin }}</span>
                <span class="item-metrics">
                  <span class="item-count is-warning">{{ formatCount(item.value) }} 次</span>
                  <span class="item-pct">{{ formatRatio(item.value, totalWindowAnomalies) }}</span>
                </span>
              </div>
              <div class="item-bar-track" aria-hidden="true">
                <span
                  class="item-bar-fill tone-warning"
                  :style="{ width: `${calcRatioPercent(item.value, totalWindowAnomalies)}%` }"
                ></span>
              </div>
            </li>
          </ul>
          <p v-else class="empty-text">窗口内无插件短路</p>
          <p v-if="remainingShortCircuitPlugins > 0" class="card-note">
            另有 {{ remainingShortCircuitPlugins }} 个插件未展开
          </p>
        </div>

        <!-- 3. 路由与配置异常 -->
        <div class="anomaly-card" :class="{ 'is-empty': routeAndConfigTotal === 0 }">
          <div class="card-head">
            <span class="card-title">
              <span
                class="card-dot"
                :class="routeAndConfigTotal > 0 ? 'tone-violet' : 'tone-muted'"
                aria-hidden="true"
              ></span>
              路由与配置异常
            </span>
            <span
              class="card-total"
              :class="{
                'is-danger': summary.configRebuildFailures > 0,
                'is-violet': summary.configRebuildFailures === 0 && routeAndConfigTotal > 0,
              }"
            >
              {{ formatCount(routeAndConfigTotal) }} 次
            </span>
          </div>

          <ul class="anomaly-list">
            <li class="anomaly-item" :class="{ 'is-zero': summary.routeMatchFailures === 0 }">
              <div class="item-head">
                <span class="item-label">404 未命中</span>
                <span class="item-metrics">
                  <span
                    class="item-count"
                    :class="{ 'is-violet': summary.routeMatchFailures > 0 }"
                  >
                    {{ formatCount(summary.routeMatchFailures) }} 次
                  </span>
                  <span v-if="summary.routeMatchFailures > 0" class="item-pct">
                    {{ formatRatio(summary.routeMatchFailures, totalWindowAnomalies) }}
                  </span>
                </span>
              </div>
              <div class="item-bar-track" aria-hidden="true">
                <span
                  v-if="summary.routeMatchFailures > 0"
                  class="item-bar-fill tone-violet"
                  :style="{
                    width: `${calcRatioPercent(summary.routeMatchFailures, totalWindowAnomalies)}%`,
                  }"
                ></span>
              </div>
            </li>

            <li class="anomaly-item" :class="{ 'is-zero': summary.configRebuildFailures === 0 }">
              <div class="item-head">
                <span class="item-label">配置热更失败</span>
                <span class="item-metrics">
                  <span
                    class="item-count"
                    :class="{ 'is-danger': summary.configRebuildFailures > 0 }"
                  >
                    {{ formatCount(summary.configRebuildFailures) }} 次
                  </span>
                  <span v-if="summary.configRebuildFailures > 0" class="item-pct">
                    {{ formatRatio(summary.configRebuildFailures, totalWindowAnomalies) }}
                  </span>
                </span>
              </div>
              <div class="item-bar-track" aria-hidden="true">
                <span
                  v-if="summary.configRebuildFailures > 0"
                  class="item-bar-fill tone-danger"
                  :style="{
                    width: `${calcRatioPercent(summary.configRebuildFailures, totalWindowAnomalies)}%`,
                  }"
                ></span>
              </div>
            </li>
          </ul>

          <p v-if="showHistoricalConfigFailures" class="card-note">
            启动以来累计热更失败 {{ formatCount(current.cumulativeConfigRebuildFailures) }} 次
          </p>
        </div>
      </div>
    </template>
  </section>
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import { formatCount } from '../../../utils/metricsMath';
import type {
  MetricsCurrentState,
  MetricsWindowSummary,
} from '../../../utils/metricsSnapshot';

const props = defineProps<{
  current: MetricsCurrentState;
  summary: MetricsWindowSummary;
  windowLabel: string;
}>();

const MAX_SHORT_CIRCUIT_PLUGINS = 5;

const topShortCircuits = computed(() =>
  props.summary.shortCircuits.slice(0, MAX_SHORT_CIRCUIT_PLUGINS)
);
const remainingShortCircuitPlugins = computed(() =>
  Math.max(0, props.summary.shortCircuits.length - MAX_SHORT_CIRCUIT_PLUGINS)
);
const showHistoricalConfigFailures = computed(
  () =>
    props.current.cumulativeConfigRebuildFailures > props.summary.configRebuildFailures
);

const routeAndConfigTotal = computed(
  () => props.summary.routeMatchFailures + props.summary.configRebuildFailures
);

const totalWindowAnomalies = computed(
  () =>
    props.summary.upstreamErrorTotal +
    props.summary.shortCircuitTotal +
    routeAndConfigTotal.value
);

function calcRatioPercent(value: number, total: number): number {
  if (total <= 0 || value <= 0) return 0;
  return Math.max(2, Math.min(100, (value / total) * 100));
}

function formatRatio(value: number, total: number): string {
  if (total <= 0 || value <= 0) return '';
  const pct = (value / total) * 100;
  return pct < 0.1 ? '<0.1%' : `${pct.toFixed(1)}%`;
}

interface DistributionSegment {
  key: string;
  label: string;
  count: number;
  percent: number;
  percentText: string;
  tone: 'danger' | 'warning' | 'violet';
}

const distributionSegments = computed<DistributionSegment[]>(() => {
  const total = totalWindowAnomalies.value;
  if (total <= 0) return [];
  const raw: Array<Omit<DistributionSegment, 'percent' | 'percentText'>> = [
    {
      key: 'upstream',
      label: '上游错误',
      count: props.summary.upstreamErrorTotal,
      tone: 'danger',
    },
    {
      key: 'plugin',
      label: '插件短路',
      count: props.summary.shortCircuitTotal,
      tone: 'warning',
    },
    {
      key: 'routeConfig',
      label: '路由与配置异常',
      count: routeAndConfigTotal.value,
      tone: 'violet',
    },
  ];
  return raw
    .filter((item) => item.count > 0)
    .map((item) => ({
      ...item,
      percent: (item.count / total) * 100,
      percentText: formatRatio(item.count, total),
    }));
});

// 异常类别数按上游错误、插件短路、404 未命中、配置热更失败（含历史累计）统计
const anomalyKinds = computed(() => {
  let count = 0;
  if (props.summary.upstreamErrorTotal > 0) count += 1;
  if (props.summary.shortCircuitTotal > 0) count += 1;
  if (props.summary.routeMatchFailures > 0) count += 1;
  if (
    props.summary.configRebuildFailures > 0 ||
    showHistoricalConfigFailures.value
  ) {
    count += 1;
  }
  return count;
});

const hasAnyAnomaly = computed(() => anomalyKinds.value > 0);

const healthTone = computed(() => {
  if (!hasAnyAnomaly.value) {
    return 'success';
  }
  if (
    props.summary.upstreamErrorTotal > 0 ||
    props.summary.configRebuildFailures > 0
  ) {
    return 'danger';
  }
  return 'warning';
});

const healthText = computed(() => {
  if (!hasAnyAnomaly.value) return '窗口内无异常';
  if (totalWindowAnomalies.value > 0) {
    return `共 ${formatCount(totalWindowAnomalies.value)} 次异常 · ${anomalyKinds.value} 类`;
  }
  return `发现 ${anomalyKinds.value} 类异常`;
});
</script>

<style scoped>
.anomaly-panel {
  padding: var(--space-4) var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.anomaly-panel.is-clean {
  padding-top: var(--space-3);
  padding-bottom: var(--space-3);
}

.panel-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: var(--space-2) var(--space-4);
  margin-bottom: var(--space-3);
}

.anomaly-panel.is-clean .panel-head {
  margin-bottom: 0;
}

.panel-head-main {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  min-width: 0;
}

.panel-title {
  margin: 0;
  font-size: var(--font-size-base);
  font-weight: 600;
  color: var(--color-text-heading);
}

.panel-subtitle {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

.panel-head-meta {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: var(--space-2) var(--space-3);
}

.health-status {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 2px 9px;
  font-size: var(--font-size-xs);
  font-weight: 500;
  line-height: 18px;
  border-radius: var(--radius-pill);
  font-variant-numeric: tabular-nums;
}

.health-status.is-success {
  color: var(--color-success-text);
  background: var(--color-success-soft);
}

.health-status.is-warning {
  color: var(--color-warning-text);
  background: var(--color-warning-soft);
}

.health-status.is-danger {
  color: var(--color-danger-text);
  background: var(--color-danger-soft);
}

.health-dot {
  width: 6px;
  height: 6px;
  background: currentColor;
  border-radius: 50%;
}

.meta-text {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

/* 顶部堆叠占比条 */
.distribution-section {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  margin-bottom: var(--space-4);
}

.stacked-bar {
  display: flex;
  gap: 2px;
  width: 100%;
  height: 7px;
  overflow: hidden;
  background: var(--color-bg-muted);
  border-radius: var(--radius-pill);
}

.bar-segment {
  min-width: 4px;
  height: 100%;
  border-radius: 2px;
  transition: width var(--transition-base);
}

.distribution-legend {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--space-2) var(--space-4);
  font-size: var(--font-size-xs);
}

.legend-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  color: var(--color-text-secondary);
  font-variant-numeric: tabular-nums;
}

.legend-dot,
.card-dot {
  flex: none;
  width: 7px;
  height: 7px;
  border-radius: 50%;
}

.legend-name {
  color: var(--color-text-tertiary);
}

.legend-stat {
  font-weight: 600;
  color: var(--color-text-heading);
}

.legend-pct {
  color: var(--color-text-muted);
}

/* 语义色工具 */
.tone-danger {
  background: var(--color-danger);
}

.tone-warning {
  background: var(--color-warning);
}

.tone-violet {
  background: var(--color-violet);
}

.tone-muted {
  background: var(--color-border-strong);
}

/* 三张对称内嵌子卡片 */
.anomaly-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: var(--space-3);
}

.anomaly-card {
  display: flex;
  flex-direction: column;
  min-width: 0;
  padding: var(--space-3) var(--space-4);
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-lg);
}

.anomaly-card.is-empty {
  opacity: 0.72;
}

.card-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  padding-bottom: var(--space-2);
  margin-bottom: var(--space-2);
  border-bottom: 1px solid var(--color-border);
}

.card-title {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: var(--font-size-sm);
  font-weight: 600;
  color: var(--color-text-heading);
}

.card-total {
  font-size: var(--font-size-sm);
  font-weight: 600;
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

.card-total.is-danger,
.item-count.is-danger {
  color: var(--color-danger-text);
}

.card-total.is-warning,
.item-count.is-warning {
  color: var(--color-warning-text);
}

.card-total.is-violet,
.item-count.is-violet {
  color: var(--color-violet-text);
}

.anomaly-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 0;
  margin: 0;
  list-style: none;
}

.anomaly-item {
  display: flex;
  flex-direction: column;
  gap: 5px;
  min-width: 0;
}

.anomaly-item.is-zero {
  opacity: 0.6;
}

.item-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: var(--space-2);
  min-width: 0;
  font-size: var(--font-size-xs);
}

.item-label {
  overflow: hidden;
  color: var(--color-text-secondary);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.item-metrics {
  display: inline-flex;
  align-items: baseline;
  gap: 6px;
  flex: none;
  font-variant-numeric: tabular-nums;
}

.item-count {
  font-weight: 600;
  color: var(--color-text-secondary);
  white-space: nowrap;
}

.item-pct {
  color: var(--color-text-muted);
  white-space: nowrap;
}

.item-bar-track {
  width: 100%;
  height: 3px;
  overflow: hidden;
  background: var(--color-bg-muted);
  border-radius: var(--radius-pill);
}

.item-bar-fill {
  display: block;
  height: 100%;
  border-radius: var(--radius-pill);
  opacity: 0.85;
  transition: width var(--transition-base);
}

.empty-text {
  margin: var(--space-1) 0 0;
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

.card-note {
  margin: var(--space-2) 0 0;
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

@media (max-width: 960px) {
  .anomaly-grid {
    grid-template-columns: 1fr;
  }
}
</style>
