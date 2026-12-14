import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { metricsApi } from '../api/console';
import type { SystemMetrics } from '../types/console';
import { getErrorMessage } from '../utils/request';

/** 实时趋势图单个采样点 */
export interface MetricsHistoryPoint {
  [key: string]: number | string;
  time: string;
  qps: number;
  wsActiveConnections: number;
  cpuUsage: number;
  memoryMB: number;
}

/** 监控轮询配置项 */
export interface UseMetricsPollingOptions {
  /** 初始自动刷新间隔（毫秒），0 表示手动刷新，默认 2000 */
  initialInterval?: number;
  /** 趋势图最多保留的历史采样点数量，默认 20 */
  maxPoints?: number;
  /** 请求连续失败时的最大退避间隔（毫秒），默认 30000 */
  maxBackoffMs?: number;
}

/**
 * 网关运行监控指标轮询与差值计算 Composable。
 *
 * 设计要点：
 * 1. 使用串行 `setTimeout` + `inFlight` 互斥锁替代 `setInterval`，彻底消除慢请求堆积
 *    以及手动点击“立即刷新”与定时轮询并发竞争造成的 QPS/CPU 差值抖动。
 * 2. 请求失败时记录可读错误态并按 2x 指数退避（上限 30s），成功后立即复位间隔并清空错误态。
 * 3. 标签页隐藏时暂停轮询；切回可见时仅在自动刷新模式（`refreshInterval > 0`）下立即拉取并恢复调度。
 * 4. 多核进程 CPU 使用率保留 >= 0 下界，不做 100% 截断以真实反映多核占用。
 */
export function useMetricsPolling(options: UseMetricsPollingOptions = {}) {
  const initialInterval = options.initialInterval ?? 2000;
  const maxPoints = options.maxPoints ?? 20;
  const maxBackoffMs = options.maxBackoffMs ?? 30_000;

  const loading = ref(false);
  const metrics = ref<SystemMetrics | null>(null);
  const lastUpdateTime = ref<string>('');
  const refreshInterval = ref<number>(initialInterval);
  const errorMessage = ref<string>('');
  const historyData = ref<MetricsHistoryPoint[]>([]);
  const currentQps = ref<number>(0);

  let timer: ReturnType<typeof setTimeout> | null = null;
  let inFlight = false;
  let isDisposed = false;
  let consecutiveFailures = 0;

  // 用于计算 QPS 与 CPU 使用率的上一周期基线值
  let lastTotalRequests = 0;
  let lastFetchTime = 0;
  let lastCpuSeconds = 0;
  let lastCpuTime = 0;

  const totalRequestsCount = computed(() => {
    if (!metrics.value) return 0;
    return metrics.value.requestsTotal.reduce((sum, item) => sum + item.value, 0);
  });

  const successRequestsCount = computed(() => {
    if (!metrics.value) return 0;
    return metrics.value.requestsTotal
      .filter((item) => item.status.startsWith('2') || item.status.startsWith('3'))
      .reduce((sum, item) => sum + item.value, 0);
  });

  const failedRequestsCount = computed(() => {
    if (!metrics.value) return 0;
    return metrics.value.requestsTotal
      .filter((item) => item.status.startsWith('4') || item.status.startsWith('5'))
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

  function clearTimer(): void {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function computeNextDelay(): number {
    const base = refreshInterval.value;
    if (base <= 0) return 0;
    if (consecutiveFailures === 0) return base;
    return Math.min(base * Math.pow(2, consecutiveFailures), maxBackoffMs);
  }

  function scheduleNext(): void {
    clearTimer();
    if (isDisposed || refreshInterval.value <= 0 || document.visibilityState === 'hidden') {
      return;
    }
    const delay = computeNextDelay();
    if (delay > 0) {
      timer = setTimeout(() => {
        void fetchMetrics();
      }, delay);
    }
  }

  async function fetchMetrics(): Promise<void> {
    if (inFlight || isDisposed) {
      return;
    }
    clearTimer();
    inFlight = true;
    loading.value = true;

    try {
      const data = await metricsApi.getSystemMetrics();
      if (isDisposed) {
        return;
      }

      consecutiveFailures = 0;
      errorMessage.value = '';
      metrics.value = data;

      const now = new Date();
      const timeStr = now.toLocaleTimeString('zh-CN', { hour12: false });
      lastUpdateTime.value = timeStr;
      const nowMs = Date.now();

      // 计算进程 CPU 使用率（支持多核超过 100%，仅保留 >= 0 下界）
      let cpuUsage = 0;
      if (lastCpuTime > 0) {
        const timeDiffSec = (nowMs - lastCpuTime) / 1000;
        const cpuDiffSec = data.cpuSecondsTotal - lastCpuSeconds;
        if (timeDiffSec > 0 && cpuDiffSec >= 0) {
          cpuUsage = Math.max(0, (cpuDiffSec / timeDiffSec) * 100);
        }
      }
      lastCpuSeconds = data.cpuSecondsTotal;
      lastCpuTime = nowMs;

      // 计算实时吞吐量 QPS
      const totalReq = data.requestsTotal.reduce((sum, item) => sum + item.value, 0);
      let qps = 0;
      if (lastFetchTime > 0) {
        const timeDiffSec = (nowMs - lastFetchTime) / 1000;
        const reqDiff = totalReq - lastTotalRequests;
        if (timeDiffSec > 0 && reqDiff >= 0) {
          qps = reqDiff / timeDiffSec;
        }
      }
      lastTotalRequests = totalReq;
      lastFetchTime = nowMs;
      currentQps.value = qps;

      const memoryMB = data.memoryResidentBytes / (1024 * 1024);

      const newPoint: MetricsHistoryPoint = {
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
    } catch (err) {
      if (isDisposed) {
        return;
      }
      consecutiveFailures = Math.min(consecutiveFailures + 1, 10);
      const reason = getErrorMessage(err, '获取监控指标失败');
      if (refreshInterval.value > 0) {
        const nextRetrySec = Math.max(1, Math.round(computeNextDelay() / 1000));
        errorMessage.value = `监控指标拉取失败：${reason}（${nextRetrySec} 秒后自动重试）`;
      } else {
        errorMessage.value = `监控指标拉取失败：${reason}`;
      }
    } finally {
      inFlight = false;
      loading.value = false;
      if (!isDisposed) {
        scheduleNext();
      }
    }
  }

  const handleVisibilityChange = () => {
    if (document.visibilityState === 'hidden') {
      clearTimer();
    } else if (refreshInterval.value > 0) {
      void fetchMetrics();
    }
  };

  watch(refreshInterval, (nextVal) => {
    consecutiveFailures = 0;
    if (nextVal <= 0) {
      clearTimer();
    } else if (!inFlight) {
      scheduleNext();
    }
  });

  onMounted(() => {
    isDisposed = false;
    void fetchMetrics();
    document.addEventListener('visibilitychange', handleVisibilityChange);
  });

  onUnmounted(() => {
    isDisposed = true;
    clearTimer();
    document.removeEventListener('visibilitychange', handleVisibilityChange);
  });

  return {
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
  };
}
