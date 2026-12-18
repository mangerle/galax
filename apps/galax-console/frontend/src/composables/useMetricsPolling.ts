import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { metricsApi } from '../api/console';
import type { SystemMetrics } from '../types/console';
import { calculateRate } from '../utils/metricsMath';
import { getErrorMessage } from '../utils/request';
import { isNoOnlineNodeError } from '../utils/runtimeErrors';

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
  /** 初始自动刷新间隔（毫秒），0 表示手动刷新，默认 5000 */
  initialInterval?: number;
  /** 趋势图最多保留的历史采样点数量，默认 20 */
  maxPoints?: number;
  /** 请求连续失败时的最大退避间隔（毫秒），默认 30000 */
  maxBackoffMs?: number;
}

export interface FetchMetricsOptions {
  /** 是否为用户手动触发：仅在手动刷新时切换 refreshing，避免后台轮询导致按钮闪烁 */
  manual?: boolean;
}

// 最小速率采样窗口：手动刷新与自动轮询间隔过近时跳过速率重算，避免 QPS/CPU 数值抖动
const MIN_RATE_SAMPLE_MS = 1000;

/**
 * 网关运行监控指标轮询与差值计算 Composable。
 *
 * 设计要点：
 * 1. 使用串行 `setTimeout` + 单飞在途 Promise 替代 `setInterval`，彻底消除慢请求堆积
 *    与并发竞争；手动刷新遇到在途请求时排队补拉一次，保证返回最新快照。
 * 2. 区分 `loading`（首次无数据加载）与 `refreshing`（手动刷新），后台轮询不触发按钮 loading。
 * 3. 请求失败时记录可读错误态并按 2x 指数退避（上限 30s），成功后立即复位间隔并清空错误态。
 * 4. 标签页隐藏时暂停轮询；切回可见时仅在自动刷新模式（`refreshInterval > 0`）下立即拉取并恢复调度。
 * 5. 多核进程 CPU 使用率保留 >= 0 下界，不做 100% 截断以真实反映多核占用。
 */
export function useMetricsPolling(options: UseMetricsPollingOptions = {}) {
  const initialInterval = options.initialInterval ?? 5000;
  const maxPoints = options.maxPoints ?? 20;
  const maxBackoffMs = options.maxBackoffMs ?? 30_000;

  const loading = ref(false);
  const refreshing = ref(false);
  const noOnlineNode = ref(false);
  const paused = ref(false);
  const metrics = ref<SystemMetrics | null>(null);
  const lastUpdateTime = ref<string>('');
  const refreshInterval = ref<number>(initialInterval);
  const errorMessage = ref<string>('');
  const historyData = ref<MetricsHistoryPoint[]>([]);
  const currentQps = ref<number>(0);

  let timer: ReturnType<typeof setTimeout> | null = null;
  let inFlight: Promise<void> | null = null;
  let manualQueued = false;
  let isDisposed = false;
  let consecutiveFailures = 0;

  // 用于计算 QPS 与 CPU 使用率的上一有效采样基线
  let lastTotalRequests: number | null = null;
  let lastFetchTime = 0;
  let lastCpuSeconds: number | null = null;
  let lastCpuTime = 0;
  let lastQps = 0;
  let lastCpuUsage = 0;

  // 请求计数单次遍历聚合，避免多个 computed 反复 filter/reduce
  const requestCounts = computed(() => {
    const items = metrics.value?.requestsTotal ?? [];
    let total = 0;
    let success = 0;
    let failed = 0;
    for (const item of items) {
      total += item.value;
      if (item.status.startsWith('2') || item.status.startsWith('3')) {
        success += item.value;
      } else if (item.status.startsWith('4') || item.status.startsWith('5')) {
        failed += item.value;
      }
    }
    return { total, success, failed };
  });

  const totalRequestsCount = computed(() => requestCounts.value.total);
  const successRequestsCount = computed(() => requestCounts.value.success);
  const failedRequestsCount = computed(() => requestCounts.value.failed);

  const successRate = computed(() => {
    const { total, success } = requestCounts.value;
    if (total === 0) return '100.0';
    return ((success / total) * 100).toFixed(1);
  });

  const currentCpuUsage = computed(() => {
    const points = historyData.value;
    if (points.length === 0) return '0.0';
    return points[points.length - 1].cpuUsage.toFixed(1);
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
    if (
      isDisposed ||
      paused.value ||
      refreshInterval.value <= 0 ||
      document.visibilityState === 'hidden'
    ) {
      return;
    }
    const delay = computeNextDelay();
    if (delay > 0) {
      timer = setTimeout(() => {
        void fetchMetrics();
      }, delay);
    }
  }

  function applySample(data: SystemMetrics, nowMs: number): void {
    const now = new Date(nowMs);
    const timeStr = now.toLocaleTimeString('zh-CN', { hour12: false });
    lastUpdateTime.value = timeStr;

    const totalReq = data.requestsTotal.reduce((sum, item) => sum + item.value, 0);

    // 首次采样仅建立基线；达到最小采样窗口后才计算速率，计数回退按 0 处理
    if (lastFetchTime === 0 || lastTotalRequests === null) {
      lastFetchTime = nowMs;
      lastTotalRequests = totalReq;
      lastQps = 0;
    } else if (nowMs - lastFetchTime >= MIN_RATE_SAMPLE_MS) {
      const rate = calculateRate(totalReq, lastTotalRequests, nowMs - lastFetchTime);
      lastQps = rate === null ? lastQps : Math.max(0, rate);
      lastFetchTime = nowMs;
      lastTotalRequests = totalReq;
    }

    // 进程 CPU 使用率（支持多核超过 100%，仅保留 >= 0 下界）
    if (lastCpuTime === 0 || lastCpuSeconds === null) {
      lastCpuTime = nowMs;
      lastCpuSeconds = data.cpuSecondsTotal;
      lastCpuUsage = 0;
    } else if (nowMs - lastCpuTime >= MIN_RATE_SAMPLE_MS) {
      const cpuRate = calculateRate(data.cpuSecondsTotal, lastCpuSeconds, nowMs - lastCpuTime);
      lastCpuUsage = cpuRate === null ? lastCpuUsage : Math.max(0, cpuRate * 100);
      lastCpuTime = nowMs;
      lastCpuSeconds = data.cpuSecondsTotal;
    }

    currentQps.value = lastQps;
    const memoryMB = data.memoryResidentBytes / (1024 * 1024);
    const newPoint: MetricsHistoryPoint = {
      time: timeStr,
      qps: Number(lastQps.toFixed(1)),
      wsActiveConnections: data.wsActiveConnections ?? 0,
      cpuUsage: Number(lastCpuUsage.toFixed(1)),
      memoryMB: Number(memoryMB.toFixed(1)),
    };

    if (historyData.value.length >= maxPoints) {
      historyData.value.shift();
    }
    historyData.value.push(newPoint);
  }

  /**
   * 拉取一次监控指标。
   *
   * 后台轮询遇到在途请求时直接复用；手动刷新遇到在途请求时等待其结束后补拉一次，
   * 避免点击被静默吞掉且保证用户拿到最新数据。
   */
  function fetchMetrics(fetchOptions: FetchMetricsOptions = {}): Promise<void> {
    if (isDisposed) {
      return Promise.resolve();
    }
    const manual = fetchOptions.manual === true;
    if (inFlight) {
      if (!manual) {
        return inFlight;
      }
      manualQueued = true;
      refreshing.value = true;
      return inFlight.then(async () => {
        if (isDisposed) {
          refreshing.value = false;
          return;
        }
        if (manualQueued) {
          manualQueued = false;
          refreshing.value = false;
          await fetchMetrics({ manual: true });
        }
      });
    }

    let task: Promise<void>;
    task = Promise.resolve().then(async () => {
      clearTimer();
      if (manual) {
        refreshing.value = true;
      } else if (!metrics.value) {
        loading.value = true;
      }
      try {
        const data = await metricsApi.getSystemMetrics();
        if (isDisposed) {
          return;
        }
        consecutiveFailures = 0;
        errorMessage.value = '';
        noOnlineNode.value = false;
        metrics.value = data;
        applySample(data, Date.now());
      } catch (err) {
        if (isDisposed) {
          return;
        }
        if (isNoOnlineNodeError(err)) {
          // 无在线节点属于等待上线的正常空态：清空快照并按基础间隔探测，不展示错误告警
          noOnlineNode.value = true;
          errorMessage.value = '';
          consecutiveFailures = 0;
          resetMetricsSnapshot();
          return;
        }
        noOnlineNode.value = false;
        consecutiveFailures = Math.min(consecutiveFailures + 1, 10);
        const reason = getErrorMessage(err, '获取监控指标失败');
        if (refreshInterval.value > 0) {
          const nextRetrySec = Math.max(1, Math.round(computeNextDelay() / 1000));
          errorMessage.value = `监控指标拉取失败：${reason}（${nextRetrySec} 秒后自动重试）`;
        } else {
          errorMessage.value = `监控指标拉取失败：${reason}`;
        }
      } finally {
        if (inFlight === task) {
          inFlight = null;
        }
        if (manual) {
          refreshing.value = false;
        }
        // loading 仅用于首次无数据时的遮罩，请求结束必须无条件收起，避免成功后被永久遮罩
        loading.value = false;
        if (!isDisposed) {
          scheduleNext();
        }
      }
    });
    inFlight = task;
    return task;
  }

  /** 手动立即刷新入口。 */
  function refreshNow(): Promise<void> {
    return fetchMetrics({ manual: true });
  }

  /** 暂停或恢复自动轮询；恢复时立即拉取一次最新快照。 */
  function togglePause(): void {
    if (refreshInterval.value <= 0) {
      return;
    }
    paused.value = !paused.value;
    if (paused.value) {
      clearTimer();
    } else {
      void fetchMetrics();
    }
  }

  function resetMetricsSnapshot(): void {
    metrics.value = null;
    historyData.value = [];
    currentQps.value = 0;
    lastUpdateTime.value = '';
    lastTotalRequests = null;
    lastFetchTime = 0;
    lastCpuSeconds = null;
    lastCpuTime = 0;
    lastQps = 0;
    lastCpuUsage = 0;
  }

  const handleVisibilityChange = () => {
    if (document.visibilityState === 'hidden') {
      clearTimer();
    } else if (refreshInterval.value > 0 && !paused.value) {
      void fetchMetrics();
    }
  };

  watch(refreshInterval, (nextVal) => {
    consecutiveFailures = 0;
    if (nextVal <= 0) {
      clearTimer();
      paused.value = false;
    } else if (!inFlight && !paused.value) {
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
    refreshing,
    noOnlineNode,
    paused,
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
    refreshNow,
    togglePause,
  };
}
