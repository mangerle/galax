import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import type { SystemMetrics } from '../src/types/console.ts';
import {
  METRICS_WINDOW_MS,
  appendSample,
  buildChartHistory,
  buildCurrentState,
  buildMetricsSample,
  classifyHttpStatus,
  computeCpuUsage,
  computeCounterDelta,
  computeFdUsagePercent,
  computeMemoryPercent,
  extractCounterSnapshot,
  formatUpstreamErrorLabel,
  formatWindowLabel,
  resolveErrorStatus,
  resolveUtilizationStatus,
  summarizeMetricsWindow,
  type MetricsSample,
} from '../src/utils/metricsSnapshot.ts';

function makeMetrics(overrides: Partial<SystemMetrics> = {}): SystemMetrics {
  return {
    activeRequests: 0,
    wsActiveConnections: 0,
    routesCount: 0,
    configRebuildFailures: 0,
    routeMatchFailures: 0,
    authFailClosedTotal: 0,
    requestsTotal: [],
    upstreamErrors: [],
    pluginShortCircuits: [],
    requestDuration: [],
    cpuSecondsTotal: 0,
    memoryResidentBytes: 0,
    memoryVirtualBytes: 0,
    systemMemoryTotalBytes: 0,
    cpuCores: 0,
    openFds: 0,
    maxFds: 0,
    ...overrides,
  };
}

interface SampleBuildSpec {
  at: number;
  metrics: SystemMetrics;
  previousMetrics: SystemMetrics | null;
  elapsedMs: number;
}

function buildSample(spec: SampleBuildSpec): MetricsSample {
  const counters = extractCounterSnapshot(spec.metrics);
  return buildMetricsSample({
    timestampMs: spec.at,
    time: '12:00:00',
    metrics: spec.metrics,
    counters,
    previousCounters: spec.previousMetrics
      ? extractCounterSnapshot(spec.previousMetrics)
      : null,
    elapsedMs: spec.elapsedMs,
    cpuCores: spec.metrics.cpuCores ?? 0,
  });
}

describe('metricsSnapshot 状态分类与增量计算测试', () => {
  it('将状态码分类为成功、4xx、5xx 与其他，折叠桶与 1xx 不混入成功', () => {
    assert.equal(classifyHttpStatus('200'), 'success');
    assert.equal(classifyHttpStatus('302'), 'success');
    assert.equal(classifyHttpStatus('404'), 'clientError');
    assert.equal(classifyHttpStatus('503'), 'serverError');
    assert.equal(classifyHttpStatus('101'), 'other');
    assert.equal(classifyHttpStatus('__other__'), 'other');
    assert.equal(classifyHttpStatus(''), 'other');
  });

  it('首帧只建立基线，后续采样按区间增量计算速率、CPU 与窗口指标', () => {
    const baseTime = 1_700_000_000_000;
    const firstMetrics = makeMetrics({
      requestsTotal: [
        { route: 'r1', method: 'GET', status: '200', value: 100 },
        { route: 'r1', method: 'GET', status: '404', value: 2 },
        { route: 'r1', method: 'GET', status: '500', value: 1 },
        { route: 'r1', method: 'GET', status: '__other__', value: 2 },
      ],
      cpuSecondsTotal: 10,
      memoryResidentBytes: 256 * 1024 ** 2,
      systemMemoryTotalBytes: 1024 ** 3,
      cpuCores: 4,
      activeRequests: 3,
      wsActiveConnections: 8,
      openFds: 50,
      maxFds: 1000,
      routeMatchFailures: 2,
      configRebuildFailures: 0,
      requestDuration: [{ route: 'r1', method: 'GET', count: 100, sum: 10, avgDurationMs: 100 }],
    });
    const first = buildSample({ at: baseTime, metrics: firstMetrics, previousMetrics: null, elapsedMs: 0 });
    assert.equal(first.qps, 0);
    assert.equal(first.cpuPerCorePercent, 0);
    assert.equal(first.cpuOverallPercent, 0);
    assert.equal(first.memoryPercent, 25);
    assert.equal(first.fdUsagePercent, 5);
    assert.equal(first.requestDeltas.success, 0);

    const secondMetrics = makeMetrics({
      requestsTotal: [
        { route: 'r1', method: 'GET', status: '200', value: 106 },
        { route: 'r1', method: 'GET', status: '404', value: 3 },
        { route: 'r1', method: 'GET', status: '500', value: 3 },
        { route: 'r1', method: 'GET', status: '__other__', value: 3 },
      ],
      upstreamErrors: [
        { route: 'r1', errorType: 'upstream_timeout', value: 3 },
        { route: 'r1', errorType: 'custom_error', value: 1 },
      ],
      pluginShortCircuits: [{ route: 'r1', plugin: 'rate_limit', status: '429', value: 2 }],
      requestDuration: [{ route: 'r1', method: 'GET', count: 110, sum: 10.5, avgDurationMs: 95 }],
      cpuSecondsTotal: 10.5,
      memoryResidentBytes: 256 * 1024 ** 2,
      systemMemoryTotalBytes: 1024 ** 3,
      cpuCores: 4,
      activeRequests: 5,
      wsActiveConnections: 12,
      openFds: 60,
      maxFds: 1000,
      routeMatchFailures: 5,
      configRebuildFailures: 1,
    });
    const second = buildSample({
      at: baseTime + 5000,
      metrics: secondMetrics,
      previousMetrics: firstMetrics,
      elapsedMs: 5000,
    });
    assert.equal(second.requestDeltas.success, 6);
    assert.equal(second.requestDeltas.clientError, 1);
    assert.equal(second.requestDeltas.serverError, 2);
    assert.equal(second.requestDeltas.other, 1);
    assert.equal(second.qps, 2);
    assert.equal(second.cpuPerCorePercent, 10);
    assert.equal(second.cpuOverallPercent, 2.5);
    assert.equal(second.activeRequests, 5);
    assert.equal(second.wsActiveConnections, 12);

    const samples = [first, second];
    const summary = summarizeMetricsWindow(samples, {
      windowMs: METRICS_WINDOW_MS,
      collectionStartMs: baseTime,
    });
    assert.equal(summary.totalRequests, 10);
    assert.equal(summary.successRequests, 6);
    assert.equal(summary.clientErrorRequests, 1);
    assert.equal(summary.serverErrorRequests, 2);
    assert.equal(summary.otherRequests, 1);
    assert.equal(summary.errorRatePercent, 30);
    assert.equal(summary.serverErrorRatePercent, 20);
    assert.equal(summary.durationCount, 10);
    assert.equal(summary.avgLatencyMs, 50);
    assert.deepEqual(summary.upstreamErrors, [
      { type: 'upstream_timeout', label: '上游超时', value: 3 },
      { type: 'custom_error', label: 'custom_error', value: 1 },
    ]);
    assert.equal(summary.upstreamErrorTotal, 4);
    assert.deepEqual(summary.shortCircuits, [{ plugin: 'rate_limit', value: 2 }]);
    assert.equal(summary.shortCircuitTotal, 2);
    assert.equal(summary.routeMatchFailures, 3);
    assert.equal(summary.configRebuildFailures, 1);
    assert.equal(summary.complete, false);
    assert.equal(summary.collectedMs, 5000);
  });

  it('计数回退时按重置处理，不产生虚假增量', () => {
    const previous = extractCounterSnapshot(
      makeMetrics({
        requestsTotal: [{ route: 'r', method: 'GET', status: '200', value: 100 }],
        cpuSecondsTotal: 50,
        requestDuration: [{ route: 'r', method: 'GET', count: 100, sum: 10, avgDurationMs: 100 }],
      })
    );
    const current = extractCounterSnapshot(
      makeMetrics({
        requestsTotal: [{ route: 'r', method: 'GET', status: '500', value: 2 }],
        cpuSecondsTotal: 0.5,
        requestDuration: [{ route: 'r', method: 'GET', count: 2, sum: 0.1, avgDurationMs: 50 }],
      })
    );
    const delta = computeCounterDelta(previous, current);
    assert.equal(delta.counterReset, true);
    assert.equal(delta.requestsByClass.serverError, 0);
    assert.equal(delta.cpuSecondsDelta, 0);
    assert.equal(delta.durationCount, 0);
  });

  it('窗口裁剪按真实时间戳保留最近 5 分钟样本', () => {
    const base = 1_700_000_000_000;
    const makePoint = (at: number) =>
      buildSample({
        at,
        metrics: makeMetrics({ activeRequests: at - base }),
        previousMetrics: null,
        elapsedMs: 0,
      });
    let samples: MetricsSample[] = [makePoint(base)];
    samples = appendSample(samples, makePoint(base + 120_000), METRICS_WINDOW_MS);
    samples = appendSample(samples, makePoint(base + 310_000), METRICS_WINDOW_MS);
    assert.deepEqual(
      samples.map((sample) => sample.timestamp),
      [base + 120_000, base + 310_000]
    );
  });

  it('滚动历史序列与窗口主口径保持一致', () => {
    const base = 1_700_000_000_000;
    const zero = makeMetrics({
      requestsTotal: [{ route: 'r', method: 'GET', status: '200', value: 0 }],
      requestDuration: [{ route: 'r', method: 'GET', count: 0, sum: 0, avgDurationMs: 0 }],
    });
    const firstAdd = makeMetrics({
      requestsTotal: [
        { route: 'r', method: 'GET', status: '200', value: 1 },
        { route: 'r', method: 'GET', status: '500', value: 1 },
      ],
      requestDuration: [{ route: 'r', method: 'GET', count: 2, sum: 0.1, avgDurationMs: 50 }],
    });
    const secondAdd = makeMetrics({
      requestsTotal: [
        { route: 'r', method: 'GET', status: '200', value: 9 },
        { route: 'r', method: 'GET', status: '500', value: 1 },
      ],
      requestDuration: [{ route: 'r', method: 'GET', count: 10, sum: 0.4, avgDurationMs: 40 }],
    });
    const samples = [
      buildSample({ at: base, metrics: zero, previousMetrics: null, elapsedMs: 0 }),
      buildSample({ at: base + 5000, metrics: firstAdd, previousMetrics: zero, elapsedMs: 5000 }),
      buildSample({
        at: base + 10000,
        metrics: secondAdd,
        previousMetrics: firstAdd,
        elapsedMs: 5000,
      }),
    ];
    const history = buildChartHistory(samples, METRICS_WINDOW_MS);
    assert.equal(history.length, 3);
    assert.equal(history[0].errorRate, 0);
    assert.equal(history[1].errorRate, 50);
    assert.equal(history[2].errorRate, 10);
    assert.equal(history[1].avgLatencyMs, 50);
    assert.equal(history[2].avgLatencyMs, 40);
    assert.equal(history[2].qps, 1.6);
    assert.equal(history[2].cumulativeRequests, 10);
  });

  it('窗口文案按实际采集时长逐步过渡到近 5 分钟', () => {
    assert.equal(formatWindowLabel(0, false), '当前');
    assert.equal(formatWindowLabel(42000, false), '近 42 秒');
    assert.equal(formatWindowLabel(90000, false), '近 1 分 30 秒');
    assert.equal(formatWindowLabel(120000, false), '近 2 分钟');
    assert.equal(formatWindowLabel(METRICS_WINDOW_MS, true), '近 5 分钟');
  });
});

describe('metricsSnapshot 比例计算与状态阈值测试', () => {
  it('CPU 使用率按核数折算整机占比并在缺少核数时降级', () => {
    assert.deepEqual(computeCpuUsage(0.5, 5000, 4), {
      perCorePercent: 10,
      overallPercent: 2.5,
    });
    assert.deepEqual(computeCpuUsage(5, 1000, 4), {
      perCorePercent: 500,
      overallPercent: 100,
    });
    assert.deepEqual(computeCpuUsage(0.5, 5000, 0), {
      perCorePercent: 10,
      overallPercent: null,
    });
    assert.deepEqual(computeCpuUsage(0.5, 0, 4), { perCorePercent: 0, overallPercent: 0 });
  });

  it('内存与 FD 比例在缺少容量时返回 null', () => {
    assert.equal(computeMemoryPercent(512, 1024), 50);
    assert.equal(computeMemoryPercent(512, 0), null);
    assert.equal(computeMemoryPercent(0, 1024), 0);
    assert.equal(computeMemoryPercent(-1, 1024), null);
    assert.equal(computeFdUsagePercent(50, 100), 50);
    assert.equal(computeFdUsagePercent(50, 0), null);
  });

  it('服务端错误率与资源利用率按阈值给出状态', () => {
    assert.equal(resolveErrorStatus(null), 'normal');
    assert.equal(resolveErrorStatus(0.5), 'normal');
    assert.equal(resolveErrorStatus(1), 'warning');
    assert.equal(resolveErrorStatus(5), 'danger');
    assert.equal(resolveUtilizationStatus(null, 75, 90), 'normal');
    assert.equal(resolveUtilizationStatus(74.9, 75, 90), 'normal');
    assert.equal(resolveUtilizationStatus(75, 75, 90), 'warning');
    assert.equal(resolveUtilizationStatus(90, 75, 90), 'danger');
  });

  it('上游错误类型映射为中文标签并保留未知类型', () => {
    assert.equal(formatUpstreamErrorLabel('connect_upstream_failed'), '上游连接失败');
    assert.equal(formatUpstreamErrorLabel('upstream_timeout'), '上游超时');
    assert.equal(formatUpstreamErrorLabel('no_available_instance'), '无可用实例');
    assert.equal(formatUpstreamErrorLabel('internal_error'), '网关内部错误');
    assert.equal(formatUpstreamErrorLabel('other_error'), 'other_error');
    assert.equal(formatUpstreamErrorLabel(''), '未知错误');
  });

  it('由最新快照与采样点构造当前视图', () => {
    const metrics = makeMetrics({
      activeRequests: 4,
      wsActiveConnections: 6,
      routesCount: 9,
      requestsTotal: [
        { route: 'r', method: 'GET', status: '200', value: 12 },
        { route: 'r', method: 'GET', status: '404', value: 2 },
        { route: 'r', method: 'GET', status: '500', value: 1 },
      ],
      routeMatchFailures: 3,
      configRebuildFailures: 1,
      memoryResidentBytes: 512,
      systemMemoryTotalBytes: 2048,
      cpuCores: 2,
      openFds: 20,
      maxFds: 100,
    });
    const sample = buildSample({
      at: 2000,
      metrics,
      previousMetrics: makeMetrics({ cpuSecondsTotal: 0 }),
      elapsedMs: 1000,
    });
    const current = buildCurrentState(metrics, sample);
    assert.equal(current.activeRequests, 4);
    assert.equal(current.wsActiveConnections, 6);
    assert.equal(current.routesCount, 9);
    assert.deepEqual(current.cumulativeRequestCounts, {
      success: 12,
      clientError: 2,
      serverError: 1,
      other: 0,
    });
    assert.equal(current.cumulativeConfigRebuildFailures, 1);
    assert.equal(current.memoryPercent, 25);
    assert.equal(current.fdUsagePercent, 20);
    assert.equal(current.cpuPerCorePercent, 0);
    assert.equal(current.cpuOverallPercent, 0);
    const empty = buildCurrentState(null, null);
    assert.equal(empty.cpuOverallPercent, null);
    assert.equal(empty.memoryPercent, null);
    assert.equal(empty.fdUsagePercent, null);
  });
});
