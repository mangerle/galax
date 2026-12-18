<template>
  <section class="anomaly-panel" aria-label="异常分布">
    <header class="panel-head">
      <h3 class="panel-title">异常分布</h3>
      <span class="panel-subtitle">{{ windowLabel }}</span>
    </header>

    <div class="anomaly-grid">
      <div class="anomaly-block">
        <div class="block-head">
          <span class="block-label">上游错误</span>
          <span class="block-total" :class="{ 'is-alert': summary.upstreamErrorTotal > 0 }">
            {{ formatCount(summary.upstreamErrorTotal) }} 次
          </span>
        </div>
        <ul v-if="summary.upstreamErrors.length > 0" class="anomaly-list">
          <li v-for="item in summary.upstreamErrors" :key="item.type" class="anomaly-row">
            <span class="row-label">{{ item.label }}</span>
            <span class="row-value">{{ formatCount(item.value) }} 次</span>
          </li>
        </ul>
        <p v-else class="empty-text">无上游错误</p>
      </div>

      <div class="anomaly-block">
        <div class="block-head">
          <span class="block-label">插件短路</span>
          <span class="block-total" :class="{ 'is-alert': summary.shortCircuitTotal > 0 }">
            {{ formatCount(summary.shortCircuitTotal) }} 次
          </span>
        </div>
        <ul v-if="topShortCircuits.length > 0" class="anomaly-list">
          <li v-for="item in topShortCircuits" :key="item.plugin" class="anomaly-row">
            <span class="row-label">{{ item.plugin }}</span>
            <span class="row-value">{{ formatCount(item.value) }} 次</span>
          </li>
        </ul>
        <p v-else class="empty-text">无插件短路</p>
        <p v-if="remainingShortCircuitPlugins > 0" class="more-note">
          另有 {{ remainingShortCircuitPlugins }} 个插件
        </p>
      </div>

      <div class="anomaly-block">
        <div class="block-head">
          <span class="block-label">路由与配置</span>
        </div>
        <dl class="kv-list">
          <div class="anomaly-row">
            <dt class="row-label">生效路由</dt>
            <dd class="row-value">{{ formatCount(current.routesCount) }} 条</dd>
          </div>
          <div class="anomaly-row">
            <dt class="row-label">404 未命中</dt>
            <dd class="row-value" :class="{ 'is-alert': summary.routeMatchFailures > 0 }">
              {{ formatCount(summary.routeMatchFailures) }} 次
            </dd>
          </div>
          <div class="anomaly-row">
            <dt class="row-label">配置热更失败</dt>
            <dd class="row-value" :class="{ 'is-alert': summary.configRebuildFailures > 0 }">
              {{ formatCount(summary.configRebuildFailures) }} 次
            </dd>
          </div>
        </dl>
        <p v-if="showHistoricalConfigFailures" class="cumulative-note">
          启动以来累计失败
          {{ formatCount(current.cumulativeConfigRebuildFailures) }} 次
        </p>
      </div>
    </div>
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
</script>

<style scoped>
.anomaly-panel {
  padding: var(--space-4) var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.panel-head {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  margin-bottom: var(--space-3);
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

.anomaly-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: var(--space-4) var(--space-6);
}

.anomaly-block {
  min-width: 0;
  padding-left: var(--space-5);
  border-left: 1px solid var(--color-border);
}

.anomaly-block:first-child {
  padding-left: 0;
  border-left: none;
}

.block-head {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}

.block-label {
  font-size: var(--font-size-sm);
  font-weight: 500;
  color: var(--color-text-secondary);
}

.block-total {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

.block-total.is-alert {
  color: var(--color-danger-text);
}

.anomaly-list,
.kv-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 0;
  margin: 0;
  list-style: none;
}

.anomaly-row {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: var(--space-3);
  min-width: 0;
  font-size: var(--font-size-xs);
}

.row-label {
  overflow: hidden;
  color: var(--color-text-tertiary);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.row-value {
  margin: 0;
  font-weight: 500;
  color: var(--color-text-secondary);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.row-value.is-alert {
  color: var(--color-danger-text);
}

.empty-text,
.more-note,
.cumulative-note {
  margin: var(--space-2) 0 0;
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

@media (max-width: 900px) {
  .anomaly-grid {
    grid-template-columns: 1fr;
  }

  .anomaly-block {
    padding: var(--space-4) 0 0;
    border-top: 1px solid var(--color-border);
    border-left: none;
  }

  .anomaly-block:first-child {
    padding-top: 0;
    border-top: none;
  }
}
</style>
