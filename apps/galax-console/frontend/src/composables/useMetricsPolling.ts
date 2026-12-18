import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { metricsApi } from '../api/console';
import type { SystemMetrics } from '../types/console';
import { formatClockTime } from '../utils/dateFormat';
import {
  METRICS_WINDOW_MS,
  appendSample,
  buildChartHistory,
  buildCurrentState,
  buildMetricsSample,
  extractCounterSnapshot,
  formatWindowLabel,
  summarizeMetricsWindow,
  type CounterSnapshot,
  type MetricsSample,
} from '../utils/metricsSnapshot';
import { getErrorMessage } from '../utils/request';
import { isNoOnlineNodeError } from '../utils/runtimeErrors';

/** 监控轮询配置项 */
export interface UseMetricsPollingOptions {
  /** 初始自动刷新间隔（毫秒），默认 5000 */
  initialInterval?: number;
  /** 趋势与窗口指标的聚合时长（毫秒），默认最近 5 分钟 */
  windowMs?: number;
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
 * 网关运行监控指标轮询与时间窗派生 Composable。
 *
 * 设计要点：
 * 1. 使用串行 `setTimeout` + 单飞在途 Promise 替代 `setInterval`，彻底消除慢请求堆积
 *    与并发竞争；手动刷新遇到在途请求时排队补拉一次，保证返回最新快照。
 * 2. 区分 `loading`（首次无数据加载）与 `refreshing`（手动刷新），后台轮询不触发按钮 loading。
 * 3. 请求失败时记录可读错误态并按 2x 指数退避（上限 30s），成功后立即复位间隔并清空错误态。
 * 4. 标签页隐藏时暂停轮询；切回可见时仅在未暂停状态下立即拉取并恢复调度。
 * 5. 历史采样按真实时间戳保留最近 5 分钟，与刷新间隔解耦；切换节点时重置基线，
 *    避免不同节点的计数器混算产生错误增量。
 */
export function useMetricsPolling(options: UseMetricsPollingOptions = {}) {
  const initialInterval = options.initialInterval ?? 5000;
  const windowMs = options.windowMs ?? METRICS_WINDOW_MS;
  const maxBackoffMs = options.maxBackoffMs ?? 30_000;

  const loading = ref(false);
  const refreshing = ref(false);
  const noOnlineNode = ref(false);
  const paused = ref(false);
  const metrics = ref<SystemMetrics | null>(null);
  const lastUpdateTime = ref<string>('');
  const refreshInterval = ref<number>(initialInterval);
  const errorMessage = ref<string>('');
  const samples = ref<MetricsSample[]>([]);
  const collectionStartMs = ref(0);

  let timer: ReturnType<typeof setTimeout> | null = null;
  let inFlight: Promise<void> | null = null;
  let manualQueued = false;
  let queuedNodeReload = false;
  let contextGeneration = 0;
  let isDisposed = false;
  let consecutiveFailures = 0;

  // 用于计算区间增量的上一累计计数基线与采样时间
  let baselineCounters: CounterSnapshot | null = null;
  let lastSampleTime = 0;

  const hasData = computed(() => metrics.value !== null);
  const latestSample = computed(() => samples.value[samples.value.length - 1] ?? null);
  const current = computed(() => buildCurrentState(metrics.value, latestSample.value));
  const windowSummary = computed(() =>
    summarizeMetricsWindow(samples.value, {
      windowMs,
      collectionStartMs: collectionStartMs.value,
    })
  );
  const windowLabel = computed(() =>
    formatWindowLabel(windowSummary.value.collectedMs, windowSummary.value.complete, windowMs)
  );
  const historyData = computed(() => buildChartHistory(samples.value, windowMs));

  function clearTimer(): void {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function computeNextDelay(): number {
    const base = refreshInterval.value;
    if (!Number.isFinite(base) || base <= 0) {
      return 0;
    }
    if (consecutiveFailures > 0) {
      return Math.min(base * Math.pow(2, consecutiveFailures), maxBackoffMs);
    }
    // 仅采集到第一个点时快速补采第二个点，让趋势图尽快形成曲线
    if (samples.value.length === 1) {
      return Math.min(base, 1200);
    }
    return base;
  }

  function scheduleNext(): void {
    clearTimer();
    if (isDisposed || paused.value || document.visibilityState === 'hidden') {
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
    const timeStr = formatClockTime(nowMs);
    lastUpdateTime.value = timeStr;
    const counters = extractCounterSnapshot(data);

    if (baselineCounters === null || lastSampleTime === 0) {
      baselineCounters = counters;
      lastSampleTime = nowMs;
      collectionStartMs.value = nowMs;
      const firstSample = buildMetricsSample({
        timestampMs: nowMs,
        time: timeStr,
        metrics: data,
        counters,
        previousCounters: null,
        elapsedMs: 0,
        cpuCores: data.cpuCores ?? 0,
      });
      samples.value = [firstSample];
      return;
    }

    const elapsedMs = nowMs - lastSampleTime;
    if (elapsedMs < MIN_RATE_SAMPLE_MS) {
      // 样本间隔过短（如手动连点）时不生成差分点，基线保留到下一次有效采样合并计算
      return;
    }

    const sample = buildMetricsSample({
      timestampMs: nowMs,
      time: timeStr,
      metrics: data,
      counters,
      previousCounters: baselineCounters,
      elapsedMs,
      cpuCores: data.cpuCores ?? 0,
    });
    baselineCounters = counters;
    lastSampleTime = nowMs;
    samples.value = appendSample(samples.value, sample, windowMs);
  }

  /**
   * 拉取一次监控指标。
   *
   * 后台轮询遇到在途请求时直接复用；手动刷新遇到在途请求时等待其结束后补拉一次，
   * 避免点击被静默吞掉且保证用户拿到最新数据。节点切换会递增上下文代数，
   * 使旧节点在途响应失效并在其结束后补拉新节点数据。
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

    const generation = contextGeneration;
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
        if (isDisposed || generation !== contextGeneration) {
          return;
        }
        consecutiveFailures = 0;
        errorMessage.value = '';
        noOnlineNode.value = false;
        metrics.value = data;
        applySample(data, Date.now());
      } catch (err) {
        if (isDisposed || generation !== contextGeneration) {
          return;
        }
        if (isNoOnlineNodeError(err)) {
          // 无在线节点属于等待上线的正常空态：清空快照并按基础间隔探测，不展示错误告警
          noOnlineNode.value = true;
          errorMessage.value = '';
          resetMetricsSnapshot();
          return;
        }
        noOnlineNode.value = false;
        consecutiveFailures = Math.min(consecutiveFailures + 1, 10);
        const reason = getErrorMessage(err, '获取监控指标失败');
        if (!paused.value) {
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
          if (queuedNodeReload && generation !== contextGeneration) {
            queuedNodeReload = false;
            void fetchMetrics();
          }
        }
      }
    });
    inFlight = task;
    return task;
  }

  /** 手动立即刷新入口；暂停状态下仅拉取一次，不恢复自动调度。 */
  function refreshNow(): Promise<void> {
    return fetchMetrics({ manual: true });
  }

  /** 暂停或恢复自动轮询；恢复时立即拉取一次最新快照。 */
  function togglePause(): void {
    paused.value = !paused.value;
    if (paused.value) {
      clearTimer();
    } else {
      void fetchMetrics();
    }
  }

  function resetMetricsSnapshot(): void {
    metrics.value = null;
    samples.value = [];
    collectionStartMs.value = 0;
    lastUpdateTime.value = '';
    baselineCounters = null;
    lastSampleTime = 0;
    consecutiveFailures = 0;
  }

  /**
   * 切换查询目标节点时重置历史与基线后重新拉取，避免跨节点计数器混算。
   * 若当前存在在途请求，递增上下文代数使其结果失效并在结束后补拉新目标。
   */
  function reloadForNodeChange(): Promise<void> {
    if (isDisposed) {
      return Promise.resolve();
    }
    resetMetricsSnapshot();
    contextGeneration += 1;
    if (inFlight) {
      queuedNodeReload = true;
      return inFlight.then(() => Promise.resolve());
    }
    return fetchMetrics();
  }

  const handleVisibilityChange = () => {
    if (document.visibilityState === 'hidden') {
      clearTimer();
    } else if (!paused.value) {
      void fetchMetrics();
    }
  };

  watch(refreshInterval, () => {
    consecutiveFailures = 0;
    if (!inFlight && !paused.value) {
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
    hasData,
    lastUpdateTime,
    refreshInterval,
    errorMessage,
    historyData,
    windowSummary,
    windowLabel,
    current,
    refreshNow,
    togglePause,
    reloadForNodeChange,
  };
}
