<template>
  <div class="card-row-title">网关业务状态</div>
  <a-row :gutter="[16, 16]" class="metrics-row">
    <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
      <div class="stat-card stat-blue">
        <div class="stat-icon">
          <svg viewBox="0 0 24 24" width="24" height="24">
            <path
              fill="currentColor"
              d="M12,2A10,10 0 0,0 2,12A10,10 0 0,0 12,22A10,10 0 0,0 22,12A10,10 0 0,0 12,2M12,4A8,8 0 0,1 20,12A8,8 0 0,1 12,20A8,8 0 0,1 4,12A8,8 0 0,1 12,4M12,6A6,6 0 0,0 6,12A6,6 0 0,0 12,18A6,6 0 0,0 18,12A6,6 0 0,0 12,6Z"
            />
          </svg>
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
        <div class="stat-icon">
          <svg viewBox="0 0 24 24" width="24" height="24">
            <path
              fill="currentColor"
              d="M12,2c-.07,0-.13,.01-.2,.02C6.54,2.5,2.5,6.54,2.02,11.8c-.02,.13-.02,.27-.02,.4,0,3.31,1.69,6.23,4.28,7.98V22h4.5v-3.75h2.48V22h4.5v-1.82c2.59-1.75,4.28-4.67,4.28-7.98,0-.13,0-.27-.02-.4C21.5,6.54,17.46,2.5,12.2,2.02c-.07-.01-.13-.02-.2-.02zm0,2c4.1,0,7.46,3.14,7.94,7.18,.04,.34,.06,.69,.06,1.05,0,2.62-1.28,4.92-3.25,6.34L16.25,19h-8.5l-.5-0.42C5.28,17.15,4,14.85,4,12.23c0-.36,.02-.71,.06-1.05C4.54,7.14,7.9,4,12,4z"
            />
          </svg>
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
  color: #595959;
  margin: 16px 0 12px 4px;
}

.metrics-row {
  margin-bottom: 12px;
}

.stat-card {
  display: flex;
  align-items: center;
  gap: 16px;
  background: #ffffff;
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
}

.stat-content {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.stat-label {
  font-size: 12px;
  color: #8c8c8c;
  margin-bottom: 4px;
}

.stat-value {
  font-size: 24px;
  font-weight: 700;
  line-height: 1.2;
  color: #262626;
}

.unit-span {
  font-size: 13px;
  font-weight: 500;
  color: #8c8c8c;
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
  color: #8c8c8c;
  margin-bottom: 4px;
  white-space: nowrap;
}

.grid-value {
  font-size: 16px;
  font-weight: 700;
  line-height: 1.2;
}

.text-dark {
  color: #262626;
}

.text-green {
  color: #52c41a;
}

.text-blue {
  color: #1890ff;
}

.text-orange {
  color: #fa8c16;
}

.text-red {
  color: #ff4d4f;
}

.stat-blue .stat-icon {
  background: rgba(24, 144, 255, 0.09);
  color: #1890ff;
}

.stat-blue .stat-value {
  color: #1890ff;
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
