<template>
  <div class="card-row-title">网关业务状态</div>
  <a-row :gutter="[16, 16]" class="metrics-row">
    <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
      <div class="stat-card stat-blue">
        <div class="stat-icon" aria-hidden="true">
          <ThunderboltOutlined />
        </div>
        <div class="stat-content">
          <div class="stat-label">实时吞吐量 (QPS)</div>
          <div class="stat-value">
            {{ currentQps.toFixed(1) }} <span class="unit-span">req/s</span>
          </div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
      <div class="stat-card stat-purple">
        <div class="stat-icon" aria-hidden="true">
          <SwapOutlined />
        </div>
        <div class="stat-content">
          <div class="stat-label">WebSocket 活跃连接</div>
          <div class="stat-value">{{ wsActiveConnections }}</div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
      <div class="stat-card stat-green grid-card">
        <div class="metrics-grid">
          <div class="grid-item">
            <span class="grid-label">处理总数</span>
            <span class="grid-value text-dark">{{ totalRequestsCount }}</span>
          </div>
          <div class="grid-item">
            <span class="grid-label">成功率</span>
            <span class="grid-value text-green">{{ successRate }}%</span>
          </div>
          <div class="grid-item">
            <span class="grid-label">成功数</span>
            <span class="grid-value text-dark">{{ successRequestsCount }}</span>
          </div>
          <div class="grid-item">
            <span class="grid-label">失败数</span>
            <span
              class="grid-value"
              :class="failedRequestsCount > 0 ? 'text-red' : 'text-dark'"
            >
              {{ failedRequestsCount }}
            </span>
          </div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
      <div
        class="stat-card grid-card"
        :class="configRebuildFailures > 0 ? 'stat-red stat-error-pulse' : 'stat-dark'"
      >
        <div class="metrics-grid">
          <div class="grid-item">
            <span class="grid-label">生效路由</span>
            <span class="grid-value text-blue">{{ routesCount }}</span>
          </div>
          <div class="grid-item">
            <span class="grid-label">404未命中</span>
            <span class="grid-value text-orange">{{ routeMatchFailures }}</span>
          </div>
          <div class="grid-item">
            <span class="grid-label">配置热更失败</span>
            <span
              class="grid-value"
              :class="configRebuildFailures > 0 ? 'text-red' : 'text-dark'"
            >
              {{ configRebuildFailures }}
            </span>
          </div>
        </div>
      </div>
    </a-col>
  </a-row>
</template>

<script lang="ts" setup>
import { SwapOutlined, ThunderboltOutlined } from '@ant-design/icons-vue';

defineProps<{
  currentQps: number;
  wsActiveConnections: number;
  totalRequestsCount: number;
  successRate: string;
  successRequestsCount: number;
  failedRequestsCount: number;
  routesCount: number;
  routeMatchFailures: number;
  configRebuildFailures: number;
}>();
</script>

<style scoped>
.card-row-title {
  font-size: 15px;
  font-weight: 600;
  color: var(--color-text-secondary);
  margin: 16px 0 12px 4px;
}

.metrics-row {
  margin-bottom: 12px;
}

.stat-card {
  display: flex;
  align-items: center;
  gap: 16px;
  background: var(--color-bg-container);
  padding: 18px 20px;
  border-radius: 12px;
  box-shadow: 0 4px 10px rgba(0, 0, 0, 0.03);
  transition: all 0.3s ease;
  height: 100%;
  border: 1px solid rgba(0, 0, 0, 0.04);
}

.stat-card:hover {
  transform: translateY(-3px);
  box-shadow: 0 8px 16px rgba(0, 0, 0, 0.07);
}

.stat-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 46px;
  height: 46px;
  border-radius: 10px;
  flex-shrink: 0;
  font-size: 22px;
}

.stat-content {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.stat-label {
  font-size: 12px;
  color: var(--color-text-muted);
  margin-bottom: 4px;
}

.stat-value {
  font-size: 24px;
  font-weight: 700;
  line-height: 1.2;
  color: var(--color-text-heading);
}

.unit-span {
  font-size: 13px;
  font-weight: 500;
  color: var(--color-text-muted);
  margin-left: 3px;
}

.grid-card {
  padding: 18px 20px !important;
}

.metrics-grid {
  display: flex;
  justify-content: space-between;
  align-items: center;
  width: 100%;
  gap: 6px;
}

.grid-item {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  flex: 1;
}

.grid-label {
  font-size: 11px;
  color: var(--color-text-muted);
  margin-bottom: 4px;
  white-space: nowrap;
}

.grid-value {
  font-size: 16px;
  font-weight: 700;
  line-height: 1.2;
}

.text-dark {
  color: var(--color-text-heading);
}

.text-green {
  color: var(--color-success);
}

.text-blue {
  color: var(--color-primary);
}

.text-orange {
  color: var(--color-warning);
}

.text-red {
  color: var(--color-danger);
}

.stat-blue .stat-icon {
  background: rgba(24, 144, 255, 0.09);
  color: var(--color-primary);
}

.stat-blue .stat-value {
  color: var(--color-primary);
}

.stat-purple .stat-icon {
  background: rgba(114, 46, 209, 0.09);
  color: #722ed1;
}

.stat-purple .stat-value {
  color: #722ed1;
}

.stat-green {
  border: 1px solid rgba(82, 196, 26, 0.15);
}

.stat-red {
  border: 1px solid rgba(255, 77, 79, 0.25);
}

.stat-dark {
  border: 1px solid rgba(89, 89, 89, 0.15);
}

@keyframes error-pulse {
  0% {
    box-shadow: 0 0 0 0 rgba(255, 77, 79, 0.4);
  }
  70% {
    box-shadow: 0 0 0 8px rgba(255, 77, 79, 0);
  }
  100% {
    box-shadow: 0 0 0 0 rgba(255, 77, 79, 0);
  }
}

.stat-error-pulse {
  animation: error-pulse 2s infinite;
}
</style>
