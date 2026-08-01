<template>
  <div class="dashboard-wrapper">
    <!-- 头部：标题与刷新控制 -->
    <div class="dashboard-header">
      <div class="header-title">
        <span class="icon-pulse"></span>
        <h2>运行监控面板</h2>
      </div>
      <div class="header-actions">
        <span class="update-time" v-if="lastUpdateTime">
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

    <!-- 第一区：网关业务指标 (一排 4 个卡片) -->
    <div class="card-row-title">网关业务状态</div>
    <a-row :gutter="[16, 16]" class="metrics-row">
      <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
        <div class="stat-card stat-blue">
          <div class="stat-icon">
            <svg viewBox="0 0 24 24" width="24" height="24">
              <path fill="currentColor" d="M12,2A10,10 0 0,0 2,12A10,10 0 0,0 12,22A10,10 0 0,0 22,12A10,10 0 0,0 12,2M12,4A8,8 0 0,1 20,12A8,8 0 0,1 12,20A8,8 0 0,1 4,12A8,8 0 0,1 12,4M12,6A6,6 0 0,0 6,12A6,6 0 0,0 12,18A6,6 0 0,0 18,12A6,6 0 0,0 12,6Z"/>
            </svg>
          </div>
          <div class="stat-content">
            <div class="stat-label">实时吞吐量 (QPS)</div>
            <div class="stat-value">{{ currentQps.toFixed(1) }} <span class="unit-span">req/s</span></div>
          </div>
        </div>
      </a-col>

      <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
        <div class="stat-card stat-purple">
          <div class="stat-icon">
            <svg viewBox="0 0 24 24" width="24" height="24">
              <path fill="currentColor" d="M12,2c-.07,0-.13,.01-.2,.02C6.54,2.5,2.5,6.54,2.02,11.8c-.02,.13-.02,.27-.02,.4,0,3.31,1.69,6.23,4.28,7.98V22h4.5v-3.75h2.48V22h4.5v-1.82c2.59-1.75,4.28-4.67,4.28-7.98,0-.13,0-.27-.02-.4C21.5,6.54,17.46,2.5,12.2,2.02c-.07-.01-.13-.02-.2-.02zm0,2c4.1,0,7.46,3.14,7.94,7.18,.04,.34,.06,.69,.06,1.05,0,2.62-1.28,4.92-3.25,6.34L16.25,19h-8.5l-.5-0.42C5.28,17.15,4,14.85,4,12.23c0-.36,.02-.71,.06-1.05C4.54,7.14,7.9,4,12,4z"/>
            </svg>
          </div>
          <div class="stat-content">
            <div class="stat-label">WebSocket 活跃连接</div>
            <div class="stat-value">{{ metrics?.wsActiveConnections ?? 0 }}</div>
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
              <span class="grid-value" :class="failedRequestsCount > 0 ? 'text-red' : 'text-dark'">{{ failedRequestsCount }}</span>
            </div>
          </div>
        </div>
      </a-col>

      <a-col :xs="24" :sm="12" :md="6" :lg="6" :xl="6">
        <div class="stat-card grid-card" :class="(metrics?.configRebuildFailures ?? 0) > 0 ? 'stat-red stat-error-pulse' : 'stat-dark'">
          <div class="metrics-grid">
            <div class="grid-item">
              <span class="grid-label">生效路由</span>
              <span class="grid-value text-blue">{{ metrics?.routesCount ?? 0 }}</span>
            </div>
            <div class="grid-item">
              <span class="grid-label">404未命中</span>
              <span class="grid-value text-orange">{{ metrics?.routeMatchFailures ?? 0 }}</span>
            </div>
            <div class="grid-item">
              <span class="grid-label">配置热更失败</span>
              <span class="grid-value" :class="(metrics?.configRebuildFailures ?? 0) > 0 ? 'text-red' : 'text-dark'">{{ metrics?.configRebuildFailures ?? 0 }}</span>
            </div>
          </div>
        </div>
      </a-col>
    </a-row>

    <!-- 第二区：网关系统资源 (一排 3 个卡片) -->
    <div class="card-row-title">网关系统资源</div>
    <a-row :gutter="[16, 16]" class="metrics-row">
      <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
        <div class="stat-card stat-orange">
          <div class="stat-icon">
            <svg viewBox="0 0 24 24" width="24" height="24">
              <path fill="currentColor" d="M12,6A6,6 0 0,1 18,12C18,14.21 16.79,16.14 15,17.12V19.18C17.91,18.1 20,15.3 20,12A8,8 0 0,0 12,4A8,8 0 0,0 4,12C4,15.3 6.09,18.1 9,19.18V17.12C7.21,16.14 6,14.21 6,12A6,6 0 0,1 12,6M12,10A2,2 0 0,0 10,12A2,2 0 0,0 12,14A2,2 0 0,0 14,12A2,2 0 0,0 12,10M12,2A10,10 0 0,0 2,12A10,10 0 0,0 12,22A10,10 0 0,0 22,12A10,10 0 0,0 12,2Z"/>
            </svg>
          </div>
          <div class="stat-content">
            <div class="stat-label">进程 CPU 使用率</div>
            <div class="stat-value">{{ currentCpuUsage }} %</div>
          </div>
        </div>
      </a-col>

      <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
        <div class="stat-card stat-green">
          <div class="stat-icon">
            <svg viewBox="0 0 24 24" width="24" height="24">
              <path fill="currentColor" d="M2,17h20v2H2v-2zm0-4h20v2H2v-2zm0-4h20v2H2V9zm0-4h20v2H2V5z"/>
            </svg>
          </div>
          <div class="stat-content">
            <div class="stat-label">常驻物理内存 (Resident Memory)</div>
            <div class="stat-value">{{ currentMemoryResidentMB }} <span class="unit-span">MB</span></div>
          </div>
        </div>
      </a-col>

      <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
        <div class="stat-card stat-blue">
          <div class="stat-icon">
            <svg viewBox="0 0 24 24" width="24" height="24">
              <path fill="currentColor" d="M14,2H6A2,2 0 0,0 4,4V20A2,2 0 0,0 6,20H18A2,2 0 0,0 20,18V8L14,2M18,18H6V4H13V9H18V18M11,12.5A1.5,1.5 0 0,1 12.5,11A1.5,1.5 0 0,1 14,12.5A1.5,1.5 0 0,1 12.5,14A1.5,1.5 0 0,1 11,12.5Z"/>
            </svg>
          </div>
          <div class="stat-content">
            <div class="stat-label">系统文件描述符 (FD)</div>
            <div class="stat-value" style="font-size: 24px; line-height: 1.2">
              {{ metrics?.openFds ?? 0 }} <span class="fd-max-label">/ {{ metrics?.maxFds ?? 0 }}</span>
            </div>
          </div>
        </div>
      </a-col>
    </a-row>

    <!-- 第三区：实时趋势曲线 (两个独立折线图左右并排) -->
    <a-row :gutter="[16, 16]" class="trend-row">
      <!-- 左：流量监控折线图 (QPS + WS) -->
      <a-col :xs="24" :lg="12">
        <a-card title="实时吞吐量与连接趋势" :bordered="false" class="trend-card" style="position: relative;">
          <template #extra>
            <div class="trend-legend">
              <span class="legend-item"><span class="legend-dot dot-blue"></span>实时吞吐量 (QPS)</span>
              <span class="legend-item"><span class="legend-dot dot-purple"></span>WS连接</span>
            </div>
          </template>
          
          <div class="trend-container">
            <div v-if="historyData.length < 2" class="chart-loading">
              <a-spin tip="正在收集流量监控指标..." />
            </div>
            
            <template v-else>
              <!-- 浮动 Tooltip 提示框 -->
              <div
                v-if="trafficHoveredIndex !== null && historyData[trafficHoveredIndex]"
                class="chart-tooltip"
                :style="{ left: getTooltipPercentX(trafficHoveredIndex) }"
              >
                <div class="tooltip-time">{{ historyData[trafficHoveredIndex].time }}</div>
                <div class="tooltip-row text-blue">
                  <span>实时吞吐量:</span> <strong>{{ historyData[trafficHoveredIndex].qps.toFixed(1) }} req/s</strong>
                </div>
                <div class="tooltip-row text-purple">
                  <span>WS连接:</span> <strong>{{ historyData[trafficHoveredIndex].wsActiveConnections }}</strong>
                </div>
              </div>

              <svg viewBox="0 0 1000 180" class="trend-svg" preserveAspectRatio="none">
                <defs>
                  <linearGradient id="blueGrad" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stop-color="#1890ff" stop-opacity="0.35" />
                    <stop offset="100%" stop-color="#1890ff" stop-opacity="0.00" />
                  </linearGradient>
                  <linearGradient id="purpleGrad" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stop-color="#722ed1" stop-opacity="0.35" />
                    <stop offset="100%" stop-color="#722ed1" stop-opacity="0.00" />
                  </linearGradient>
                </defs>
                <line x1="10" y1="10" x2="990" y2="10" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="50" x2="990" y2="50" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="90" x2="990" y2="90" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="130" x2="990" y2="130" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="170" x2="990" y2="170" stroke="#f5f5f5" stroke-width="1.5" />

                <path :d="qpsPath.area" fill="url(#blueGrad)" />
                <path :d="qpsPath.line" fill="none" stroke="#1890ff" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />

                <path :d="wsConnectionsPath.area" fill="url(#purpleGrad)" />
                <path :d="wsConnectionsPath.line" fill="none" stroke="#722ed1" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />

                <!-- 垂直虚线 -->
                <line
                  v-if="trafficHoveredIndex !== null && historyData[trafficHoveredIndex]"
                  :x1="getX(trafficHoveredIndex)"
                  y1="10"
                  :x2="getX(trafficHoveredIndex)"
                  y2="170"
                  stroke="#d9d9d9"
                  stroke-dasharray="3,3"
                  stroke-width="1"
                />

                <!-- 焦点圆圈 -->
                <g v-if="trafficHoveredIndex !== null && historyData[trafficHoveredIndex]">
                  <circle :cx="getX(trafficHoveredIndex)" :cy="getY(trafficHoveredIndex, 'qps')" r="5" fill="#1890ff" stroke="#ffffff" stroke-width="2" />
                  <circle :cx="getX(trafficHoveredIndex)" :cy="getY(trafficHoveredIndex, 'wsActiveConnections')" r="5" fill="#722ed1" stroke="#ffffff" stroke-width="2" />
                </g>

                <!-- 交互感应触发区 -->
                <rect
                  v-for="(_, idx) in historyData"
                  :key="idx"
                  :x="getX(idx) - (1000 / (maxPoints - 1)) / 2"
                  y="0"
                  :width="1000 / (maxPoints - 1)"
                  height="180"
                  fill="transparent"
                  style="cursor: pointer"
                  @mouseenter="trafficHoveredIndex = idx"
                  @mouseleave="trafficHoveredIndex = null"
                />
              </svg>
            </template>
          </div>
          
          <div class="chart-footer">
            <div class="time-labels" v-if="historyData.length >= 2">
              <span>{{ historyData[0].time }}</span>
              <span>{{ historyData[Math.floor(historyData.length / 2)].time }}</span>
              <span>{{ historyData[historyData.length - 1].time }}</span>
            </div>
          </div>
        </a-card>
      </a-col>

      <!-- 右：资源监控折线图 (CPU + RSS) -->
      <a-col :xs="24" :lg="12">
        <a-card title="实时系统资源趋势" :bordered="false" class="trend-card" style="position: relative;">
          <template #extra>
            <div class="trend-legend">
              <span class="legend-item"><span class="legend-dot dot-orange"></span>CPU使用率</span>
              <span class="legend-item"><span class="legend-dot dot-green"></span>物理内存</span>
            </div>
          </template>
          
          <div class="trend-container">
            <div v-if="historyData.length < 2" class="chart-loading">
              <a-spin tip="正在收集系统资源指标..." />
            </div>
            
            <template v-else>
              <!-- 浮动 Tooltip 提示框 -->
              <div
                v-if="resourceHoveredIndex !== null && historyData[resourceHoveredIndex]"
                class="chart-tooltip"
                :style="{ left: getTooltipPercentX(resourceHoveredIndex) }"
              >
                <div class="tooltip-time">{{ historyData[resourceHoveredIndex].time }}</div>
                <div class="tooltip-row text-orange">
                  <span>CPU使用率:</span> <strong>{{ historyData[resourceHoveredIndex].cpuUsage }} %</strong>
                </div>
                <div class="tooltip-row text-green">
                  <span>物理内存:</span> <strong>{{ historyData[resourceHoveredIndex].memoryMB }} MB</strong>
                </div>
              </div>

              <svg viewBox="0 0 1000 180" class="trend-svg" preserveAspectRatio="none">
                <defs>
                  <linearGradient id="orangeGrad" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stop-color="#fa8c16" stop-opacity="0.35" />
                    <stop offset="100%" stop-color="#fa8c16" stop-opacity="0.00" />
                  </linearGradient>
                  <linearGradient id="greenGrad" x1="0" y1="0" x2="0" y2="1">
                    <stop offset="0%" stop-color="#52c41a" stop-opacity="0.35" />
                    <stop offset="100%" stop-color="#52c41a" stop-opacity="0.00" />
                  </linearGradient>
                </defs>
                <line x1="10" y1="10" x2="990" y2="10" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="50" x2="990" y2="50" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="90" x2="990" y2="90" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="130" x2="990" y2="130" stroke="#f0f0f0" stroke-width="1" />
                <line x1="10" y1="170" x2="990" y2="170" stroke="#f5f5f5" stroke-width="1.5" />

                <path :d="cpuUsagePath.area" fill="url(#orangeGrad)" />
                <path :d="cpuUsagePath.line" fill="none" stroke="#fa8c16" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />

                <path :d="memoryMBPath.area" fill="url(#greenGrad)" />
                <path :d="memoryMBPath.line" fill="none" stroke="#52c41a" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />

                <!-- 垂直虚线 -->
                <line
                  v-if="resourceHoveredIndex !== null && historyData[resourceHoveredIndex]"
                  :x1="getX(resourceHoveredIndex)"
                  y1="10"
                  :x2="getX(resourceHoveredIndex)"
                  y2="170"
                  stroke="#d9d9d9"
                  stroke-dasharray="3,3"
                  stroke-width="1"
                />

                <!-- 焦点圆圈 -->
                <g v-if="resourceHoveredIndex !== null && historyData[resourceHoveredIndex]">
                  <circle :cx="getX(resourceHoveredIndex)" :cy="getY(resourceHoveredIndex, 'cpuUsage')" r="5" fill="#fa8c16" stroke="#ffffff" stroke-width="2" />
                  <circle :cx="getX(resourceHoveredIndex)" :cy="getY(resourceHoveredIndex, 'memoryMB')" r="5" fill="#52c41a" stroke="#ffffff" stroke-width="2" />
                </g>

                <!-- 交互感应触发区 -->
                <rect
                  v-for="(_, idx) in historyData"
                  :key="idx"
                  :x="getX(idx) - (1000 / (maxPoints - 1)) / 2"
                  y="0"
                  :width="1000 / (maxPoints - 1)"
                  height="180"
                  fill="transparent"
                  style="cursor: pointer"
                  @mouseenter="resourceHoveredIndex = idx"
                  @mouseleave="resourceHoveredIndex = null"
                />
              </svg>
            </template>
          </div>
          
          <div class="chart-footer">
            <div class="time-labels" v-if="historyData.length >= 2">
              <span>{{ historyData[0].time }}</span>
              <span>{{ historyData[Math.floor(historyData.length / 2)].time }}</span>
              <span>{{ historyData[historyData.length - 1].time }}</span>
            </div>
          </div>
        </a-card>
      </a-col>
    </a-row>
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import request from '../../utils/request';
import { useUserStore } from '../../stores/user';

// 数据结构定义
interface RequestMetric {
  route: string;
  method: string;
  status: string;
  value: number;
}

interface UpstreamErrorMetric {
  route: string;
  errorType: string;
  value: number;
}

interface PluginShortCircuitMetric {
  route: string;
  plugin: string;
  status: string;
  value: number;
}

interface RequestDurationMetric {
  route: string;
  method: string;
  count: number;
  sum: number;
  avgDurationMs: number;
}

interface SystemMetrics {
  activeRequests: number;
  wsActiveConnections: number;
  routesCount: number;
  configRebuildFailures: number;
  routeMatchFailures: number;
  requestsTotal: RequestMetric[];
  upstreamErrors: UpstreamErrorMetric[];
  pluginShortCircuits: PluginShortCircuitMetric[];
  requestDuration: RequestDurationMetric[];
  cpuSecondsTotal: number;
  memoryResidentBytes: number;
  memoryVirtualBytes: number;
  openFds: number;
  maxFds: number;
}

interface HistoryPoint {
  time: string;
  qps: number;
  wsActiveConnections: number;
  cpuUsage: number;
  memoryMB: number;
}

const loading = ref(false);
const metrics = ref<SystemMetrics | null>(null);
const lastUpdateTime = ref<string>('');
const refreshInterval = ref<number>(2000); // 默认2秒自动刷新
let timer: ReturnType<typeof setInterval> | null = null;

// 时序数据存储
const historyData = ref<HistoryPoint[]>([]);
const maxPoints = 20;

// 独立的图表悬浮数据索引跟踪
const trafficHoveredIndex = ref<number | null>(null);
const resourceHoveredIndex = ref<number | null>(null);

// 用于计算 QPS 与 CPU 的状态值
const lastTotalRequests = ref<number>(0);
const lastFetchTime = ref<number>(0);
const currentQps = ref<number>(0);

const lastCpuSeconds = ref<number>(0);
const lastCpuTime = ref<number>(0);

// 瞬时值统计计算
const totalRequestsCount = computed(() => {
  if (!metrics.value) return 0;
  return metrics.value.requestsTotal.reduce((sum, item) => sum + item.value, 0);
});

const successRequestsCount = computed(() => {
  if (!metrics.value) return 0;
  return metrics.value.requestsTotal
    .filter(item => item.status.startsWith('2') || item.status.startsWith('3'))
    .reduce((sum, item) => sum + item.value, 0);
});

const failedRequestsCount = computed(() => {
  if (!metrics.value) return 0;
  return metrics.value.requestsTotal
    .filter(item => item.status.startsWith('4') || item.status.startsWith('5'))
    .reduce((sum, item) => sum + item.value, 0);
});

const successRate = computed(() => {
  const total = totalRequestsCount.value;
  if (total === 0) return '100.0';
  return ((successRequestsCount.value / total) * 100).toFixed(1);
});

const currentCpuUsage = computed(() => {
  if (historyData.value.length === 0) return '0.0';
  return historyData.value[historyData.value.length - 1].cpuUsage.toFixed(1);
});

const currentMemoryResidentMB = computed(() => {
  if (!metrics.value) return '0.0';
  return (metrics.value.memoryResidentBytes / (1024 * 1024)).toFixed(1);
});

// 计算单个点X轴坐标 (SVG 1000px 尺寸)
function getX(index: number): number {
  const width = 1000;
  const padding = 10;
  return padding + (index * (width - padding * 2)) / (maxPoints - 1);
}

// 计算 Tooltip 绝对定位的 CSS 百分比值，使其精准停在对应垂直线上
function getTooltipPercentX(index: number): string {
  const paddingPercent = 1;
  const percent = paddingPercent + (index * (100 - paddingPercent * 2)) / (maxPoints - 1);
  return `${percent}%`;
}

// 缓存各指标当前最大值，防止循环渲染中重复执行 .map 计算导致 O(n²) 性能退化
const maxVals = computed(() => {
  const history = historyData.value;
  if (history.length === 0) {
    return { qps: 5, wsActiveConnections: 1, cpuUsage: 10, memoryMB: 50 };
  }
  return {
    qps: Math.max(5, ...history.map(d => d.qps), 2),
    wsActiveConnections: Math.max(1, ...history.map(d => d.wsActiveConnections), 2),
    cpuUsage: Math.max(10, ...history.map(d => d.cpuUsage), 5),
    memoryMB: Math.max(50, ...history.map(d => d.memoryMB)) * 1.1,
  };
});

// 计算单个点Y轴坐标
function getY(index: number, key: keyof Omit<HistoryPoint, 'time'>): number {
  if (!historyData.value[index]) return 0;
  const height = 180;
  const padding = 10;
  const val = historyData.value[index][key] as number;
  const maxVal = maxVals.value[key] || 1;
  return height - padding - (val / maxVal) * (height - padding * 2);
}

// 计算 SVG path d 属性
function generatePath(key: keyof Omit<HistoryPoint, 'time'>): { line: string; area: string } {
  if (historyData.value.length < 2) return { line: '', area: '' };

  const height = 180;
  const padding = 10;

  const points = historyData.value.map((_, index) => {
    return { x: getX(index), y: getY(index, key) };
  });

  let linePath = `M ${points[0].x} ${points[0].y}`;
  for (let i = 1; i < points.length; i++) {
    linePath += ` L ${points[i].x} ${points[i].y}`;
  }

  const lastIdx = points.length - 1;
  const areaPath = `${linePath} L ${points[lastIdx].x} ${height - padding} L ${points[0].x} ${height - padding} Z`;

  return { line: linePath, area: areaPath };
}

const qpsPath = computed(() => generatePath('qps'));
const wsConnectionsPath = computed(() => generatePath('wsActiveConnections'));
const cpuUsagePath = computed(() => generatePath('cpuUsage'));
const memoryMBPath = computed(() => generatePath('memoryMB'));

// 获取服务指标接口数据
async function fetchMetrics() {
  loading.value = true;
  try {
    const res = await request.get('/system/metrics');
    const data = res as any as SystemMetrics;
    metrics.value = data;
    
    const now = new Date();
    const timeStr = now.toLocaleTimeString('zh-CN', { hour12: false });
    lastUpdateTime.value = timeStr;

    const nowMs = Date.now();

    // 1. 计算 CPU 使用率
    let cpuUsage = 0;
    if (lastCpuTime.value > 0) {
      const timeDiffSec = (nowMs - lastCpuTime.value) / 1000;
      const cpuDiffSec = data.cpuSecondsTotal - lastCpuSeconds.value;
      if (timeDiffSec > 0 && cpuDiffSec >= 0) {
        cpuUsage = (cpuDiffSec / timeDiffSec) * 100;
        if (cpuUsage > 100) cpuUsage = 100;
      }
    }
    lastCpuSeconds.value = data.cpuSecondsTotal;
    lastCpuTime.value = nowMs;

    // 2. 计算 QPS 吞吐量
    const totalReq = data.requestsTotal.reduce((sum, item) => sum + item.value, 0);
    let qps = 0;
    if (lastFetchTime.value > 0) {
      const timeDiffSec = (nowMs - lastFetchTime.value) / 1000;
      const reqDiff = totalReq - lastTotalRequests.value;
      if (timeDiffSec > 0 && reqDiff >= 0) {
        qps = reqDiff / timeDiffSec;
      }
    }
    lastTotalRequests.value = totalReq;
    lastFetchTime.value = nowMs;
    currentQps.value = qps;

    const memoryMB = data.memoryResidentBytes / (1024 * 1024);

    // 添加历史数据点
    const newPoint: HistoryPoint = {
      time: timeStr,
      qps: Number(qps.toFixed(1)),
      wsActiveConnections: data.wsActiveConnections ?? 0,
      cpuUsage: Number(cpuUsage.toFixed(1)),
      memoryMB: Number(memoryMB.toFixed(1)),
    };
    
    if (historyData.value.length >= maxPoints) {
      historyData.value.shift();
    }
    historyData.value.push(newPoint);

  } catch (e) {
    console.error('获取监控指标失败', e);
  } finally {
    loading.value = false;
  }
}

// 自动刷新逻辑
function startTimer() {
  stopTimer();
  // 指标接口为 admin-only:user 角色不轮询,避免每 2 秒一次 403 与无效后端负载
  if (!useUserStore().isAdmin()) {
    return;
  }
  if (refreshInterval.value > 0) {
    timer = setInterval(fetchMetrics, refreshInterval.value);
  }
}

function stopTimer() {
  if (timer) {
    clearInterval(timer);
    timer = null;
  }
}

watch(refreshInterval, () => {
  startTimer();
});

onMounted(() => {
  fetchMetrics();
  startTimer();
});

onUnmounted(() => {
  stopTimer();
});
</script>

<style scoped>
.dashboard-wrapper {
  padding: 8px 0;
}

/* 头部样式 */
.dashboard-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 24px;
  background: #ffffff;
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
  color: #1f1f1f;
}

.icon-pulse {
  width: 10px;
  height: 10px;
  background-color: #1890ff;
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
  color: #8c8c8c;
  margin-right: 16px;
}

.card-row-title {
  font-size: 15px;
  font-weight: 600;
  color: #595959;
  margin: 16px 0 12px 4px;
}

/* 卡片样式 */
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

.fd-max-label {
  font-size: 13px;
  font-weight: 500;
  color: #bfbfbf;
}

.stat-sub-values {
  display: flex;
  flex-direction: column;
  font-size: 12px;
  gap: 2px;
}

.sub-val {
  color: #8c8c8c;
}

.green-text {
  color: #52c41a;
  font-weight: 700;
}

.orange-text {
  color: #fa8c16;
  font-weight: 700;
}

.red-text {
  color: #ff4d4f;
  font-weight: 700;
}

/* 卡片内部指标网格排版 CSS */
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

/* 卡片类型颜色 */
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

.stat-orange .stat-icon {
  background: rgba(250, 140, 22, 0.09);
  color: #fa8c16;
}
.stat-orange .stat-value {
  color: #fa8c16;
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

/* 实时流量趋势图 */
.trend-row {
  margin-top: 12px;
  margin-bottom: 20px;
}

.trend-card {
  border-radius: 12px;
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.03);
}

.trend-legend {
  display: flex;
  gap: 16px;
  margin-right: 8px;
}

.legend-item {
  font-size: 13px;
  color: #595959;
  display: flex;
  align-items: center;
  gap: 6px;
}

.legend-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  display: inline-block;
}

.dot-blue {
  background-color: #1890ff;
}

.dot-purple {
  background-color: #722ed1;
}

.dot-orange {
  background-color: #fa8c16;
}

.dot-green {
  background-color: #52c41a;
}

.trend-container {
  height: 190px;
  position: relative;
  width: 100%;
}

.chart-loading {
  display: flex;
  justify-content: center;
  align-items: center;
  height: 100%;
}

.trend-svg {
  width: 100%;
  height: 100%;
  overflow: visible;
}

.chart-footer {
  margin-top: 12px;
  border-top: 1px solid #f0f0f0;
  padding-top: 12px;
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.time-labels {
  display: flex;
  justify-content: space-between;
  width: 100%;
  max-width: 980px;
  padding: 0 10px;
  font-size: 12px;
  color: #bfbfbf;
}

/* 精美漂浮提示框 Tooltip 样式 */
.chart-tooltip {
  position: absolute;
  top: 10px;
  transform: translateX(-50%);
  background: rgba(38, 38, 38, 0.85);
  backdrop-filter: blur(4px);
  color: #ffffff;
  padding: 8px 12px;
  border-radius: 8px;
  font-size: 12px;
  pointer-events: none;
  z-index: 100;
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.15);
  border: 1px solid rgba(255, 255, 255, 0.1);
  min-width: 130px;
  transition: left 0.12s cubic-bezier(0.215, 0.61, 0.355, 1);
}

.tooltip-time {
  font-weight: 600;
  margin-bottom: 6px;
  border-bottom: 1px solid rgba(255, 255, 255, 0.15);
  padding-bottom: 4px;
  color: rgba(255, 255, 255, 0.7);
}

.tooltip-row {
  display: flex;
  justify-content: space-between;
  margin-bottom: 2px;
  gap: 8px;
}

.tooltip-row strong {
  font-weight: 700;
}
</style>
