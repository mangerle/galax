<template>
  <div class="overview-panel">
    <section class="overview-section">
      <div class="overview-section-header">
        <h3 class="overview-section-title">网关业务状态</h3>
        <span class="overview-section-subtitle">实时吞吐、请求质量与路由配置</span>
      </div>
      <div class="metrics-grid business-grid">
        <div class="metric-cell">
          <StatCard
            flat
            label="实时吞吐量 (QPS)"
            :value="currentQps.toFixed(1)"
            unit="req/s"
            :icon="ThunderboltOutlined"
            tone="primary"
          />
        </div>

        <div class="metric-cell">
          <StatCard
            flat
            label="WebSocket 活跃连接"
            :value="wsActiveConnections"
            :icon="SwapOutlined"
            tone="violet"
          />
        </div>

        <div class="metric-cell">
          <StatCard flat label="请求统计" :icon="PieChartOutlined" tone="success">
            <div class="stat-breakdown">
              <div class="breakdown-item">
                <span class="breakdown-label">处理总数</span>
                <span class="breakdown-value">{{ totalRequestsCount }}</span>
              </div>
              <div class="breakdown-item">
                <span class="breakdown-label">成功率</span>
                <span class="breakdown-value">{{ successRate }}%</span>
              </div>
              <div class="breakdown-item">
                <span class="breakdown-label">成功数</span>
                <span class="breakdown-value">{{ successRequestsCount }}</span>
              </div>
              <div class="breakdown-item">
                <span class="breakdown-label">失败数</span>
                <span class="breakdown-value" :class="{ 'is-danger': failedRequestsCount > 0 }">
                  {{ failedRequestsCount }}
                </span>
              </div>
            </div>
          </StatCard>
        </div>

        <div class="metric-cell">
          <StatCard
            flat
            label="路由与配置"
            :icon="DeploymentUnitOutlined"
            tone="primary"
            :status="configRebuildFailures > 0 ? 'danger' : 'normal'"
            :hint="configRebuildFailures > 0 ? '存在配置热更新失败' : ''"
          >
            <div class="stat-breakdown breakdown-three">
              <div class="breakdown-item">
                <span class="breakdown-label">生效路由</span>
                <span class="breakdown-value">{{ routesCount }}</span>
              </div>
              <div class="breakdown-item">
                <span class="breakdown-label">404 未命中</span>
                <span class="breakdown-value">{{ routeMatchFailures }}</span>
              </div>
              <div class="breakdown-item">
                <span class="breakdown-label">配置热更失败</span>
                <span class="breakdown-value" :class="{ 'is-danger': configRebuildFailures > 0 }">
                  {{ configRebuildFailures }}
                </span>
              </div>
            </div>
          </StatCard>
        </div>
      </div>
    </section>

    <div class="overview-divider" aria-hidden="true"></div>

    <section class="overview-section">
      <div class="overview-section-header">
        <h3 class="overview-section-title">网关系统资源</h3>
        <span class="overview-section-subtitle">进程 CPU、常驻内存与文件描述符</span>
      </div>
      <div class="metrics-grid resource-grid">
        <div class="metric-cell">
          <StatCard
            flat
            label="进程 CPU 使用率"
            :value="cpuUsage"
            unit="%"
            :icon="DashboardOutlined"
            tone="warning"
            :status="cpuStatus"
            :hint="cpuHint"
          />
        </div>

        <div class="metric-cell">
          <StatCard
            flat
            label="常驻物理内存 (Resident Memory)"
            :value="memoryResidentMB"
            unit="MB"
            :icon="HddOutlined"
            tone="success"
          />
        </div>

        <div class="metric-cell">
          <StatCard
            flat
            label="系统文件描述符 (FD)"
            :value="openFds"
            :unit="`/ ${maxFds}`"
            :icon="FolderOpenOutlined"
            tone="primary"
            :status="fdStatus"
            :hint="fdHint"
          />
        </div>
      </div>
    </section>
  </div>
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import {
  DashboardOutlined,
  DeploymentUnitOutlined,
  FolderOpenOutlined,
  HddOutlined,
  PieChartOutlined,
  SwapOutlined,
  ThunderboltOutlined,
} from '@ant-design/icons-vue';
import StatCard, { type StatStatus } from './StatCard.vue';

const props = defineProps<{
  currentQps: number;
  wsActiveConnections: number;
  totalRequestsCount: number;
  successRate: string;
  successRequestsCount: number;
  failedRequestsCount: number;
  routesCount: number;
  routeMatchFailures: number;
  configRebuildFailures: number;
  cpuUsage: string;
  memoryResidentMB: string;
  openFds: number;
  maxFds: number;
}>();

const cpuStatus = computed<StatStatus>(() => {
  const value = Number(props.cpuUsage);
  if (!Number.isFinite(value)) return 'normal';
  if (value >= 90) return 'danger';
  if (value >= 75) return 'warning';
  return 'normal';
});

const cpuHint = computed(() => {
  if (cpuStatus.value === 'danger') return 'CPU 使用率过高，请关注网关负载';
  if (cpuStatus.value === 'warning') return 'CPU 使用率偏高';
  return '';
});

const fdStatus = computed<StatStatus>(() => {
  if (props.maxFds <= 0) return 'normal';
  const ratio = props.openFds / props.maxFds;
  if (ratio >= 0.9) return 'danger';
  if (ratio >= 0.75) return 'warning';
  return 'normal';
});

const fdHint = computed(() => {
  if (fdStatus.value === 'danger') return '文件描述符接近上限';
  if (fdStatus.value === 'warning') return '文件描述符使用率偏高';
  return '';
});
</script>

<style scoped>
.overview-panel {
  padding: var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.overview-section-header {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  flex-wrap: wrap;
  margin-bottom: var(--space-4);
}

.overview-section-title {
  margin: 0;
  font-size: var(--font-size-base);
  font-weight: 600;
  color: var(--color-text-heading);
}

.overview-section-subtitle {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.metrics-grid {
  display: grid;
  gap: var(--space-4) 0;
}

.business-grid {
  grid-template-columns: repeat(4, minmax(0, 1fr));
}

.resource-grid {
  grid-template-columns: repeat(3, minmax(0, 1fr));
}

.metric-cell {
  min-width: 0;
  padding: 0 var(--space-5);
  border-left: 1px solid var(--color-border);
}

.metric-cell:first-child {
  padding-left: 0;
  border-left: none;
}

.metric-cell:last-child {
  padding-right: 0;
}

.overview-divider {
  height: 1px;
  margin: var(--space-5) 0;
  background: var(--color-border);
}

.stat-breakdown {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: var(--space-2) var(--space-4);
}

.stat-breakdown.breakdown-three {
  grid-template-columns: repeat(3, minmax(0, 1fr));
}

.breakdown-item {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.breakdown-label {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
  white-space: nowrap;
}

.breakdown-value {
  font-size: var(--font-size-lg);
  font-weight: 600;
  line-height: 1.3;
  color: var(--color-text-heading);
  font-variant-numeric: tabular-nums;
}

.breakdown-value.is-danger {
  color: var(--color-danger-text);
}

@media (max-width: 1200px) {
  .business-grid {
    grid-template-columns: repeat(2, minmax(0, 1fr));
    row-gap: var(--space-5);
  }

  .business-grid .metric-cell:nth-child(odd) {
    padding-left: 0;
    border-left: none;
  }

  .business-grid .metric-cell:nth-child(even) {
    padding-right: 0;
  }

  .business-grid .metric-cell:nth-child(n + 3) {
    padding-top: var(--space-4);
    border-top: 1px solid var(--color-border);
  }
}

@media (max-width: 900px) {
  .resource-grid {
    grid-template-columns: 1fr;
    row-gap: var(--space-5);
  }

  .resource-grid .metric-cell {
    padding: var(--space-4) 0 0;
    border-top: 1px solid var(--color-border);
    border-left: none;
  }

  .resource-grid .metric-cell:first-child {
    padding-top: 0;
    border-top: none;
  }
}

@media (max-width: 640px) {
  .overview-panel {
    padding: var(--space-4);
  }

  .business-grid {
    grid-template-columns: 1fr;
    row-gap: var(--space-5);
  }

  .business-grid .metric-cell {
    padding: var(--space-4) 0 0;
    border-top: 1px solid var(--color-border);
    border-right: none;
    border-left: none;
  }

  .business-grid .metric-cell:first-child {
    padding-top: 0;
    border-top: none;
  }
}
</style>
