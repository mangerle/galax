/**
 * 监控指标快照差分与时间窗聚合纯函数。
 *
 * 设计要点：
 * 1. 后端 `/system/metrics` 只暴露累计计数器与瞬时 gauge，本模块在其上统一派生
 *    采样间隔速率、状态码分类增量、窗口聚合与阈值状态，避免各组件重复计算。
 * 2. 所有窗口指标基于带毫秒时间戳的采样序列计算，窗口长度固定为 5 分钟而不依赖
 *    刷新间隔；首帧仅建立计数基线，不把启动以来累计值误计为窗口增量。
 * 3. 计数器回退（网关进程重启等）按重置处理并重新建立基线，避免产生假尖峰。
 */

import type { SystemMetrics } from '../types/console.ts';

/** 监控面板统一聚合窗口：最近 5 分钟。 */
export const METRICS_WINDOW_MS = 5 * 60 * 1000;
/** 历史采样点数量上限，防止极高频手动刷新导致内存无界增长。 */
const MAX_HISTORY_SAMPLES = 900;

export type MetricStatus = 'normal' | 'warning' | 'danger';
export type StatusClass = 'success' | 'clientError' | 'serverError' | 'other';

export interface StatusClassCounts {
  success: number;
  clientError: number;
  serverError: number;
  other: number;
}

export interface ErrorTypeSummary {
  type: string;
  label: string;
  value: number;
}

export interface ShortCircuitSummary {
  plugin: string;
  value: number;
}

/** 当前瞬时指标视图：gauge 来自最新快照，速度类指标来自最新采样点。 */
export interface MetricsCurrentState {
  qps: number;
  activeRequests: number;
  wsActiveConnections: number;
  cpuPerCorePercent: number;
  /** 整机 CPU 占比，节点未上报总核数时为 null。 */
  cpuOverallPercent: number | null;
  cpuCores: number;
  memoryBytes: number;
  /** 进程常驻内存占宿主内存比例，节点未上报总内存时为 null。 */
  memoryPercent: number | null;
  systemMemoryTotalBytes: number;
  openFds: number;
  maxFds: number;
  /** FD 使用率，节点未上报上限时为 null。 */
  fdUsagePercent: number | null;
  routesCount: number;
  /** 启动以来按状态分类累计的请求数，用于展示总请求/失败/4xx/5xx 计数 */
  cumulativeRequestCounts: StatusClassCounts;
  cumulativeConfigRebuildFailures: number;
}

/** 单个采样点：包含区间增量与瞬时值，供窗口聚合与趋势图共同消费。 */
export interface MetricsSample {
  timestamp: number;
  time: string;
  qps: number;
  activeRequests: number;
  wsActiveConnections: number;
  cpuPerCorePercent: number;
  cpuOverallPercent: number | null;
  memoryPercent: number | null;
  fdUsagePercent: number | null;
  requestDeltas: StatusClassCounts;
  upstreamErrorDeltas: Record<string, number>;
  shortCircuitDeltas: Record<string, number>;
  durationCountDelta: number;
  durationSumDeltaSeconds: number;
  routeMatchFailuresDelta: number;
  configRebuildFailuresDelta: number;
  /** 当前时刻网关启动以来累计请求总数 */
  cumulativeRequests: number;
}

/** 趋势图与 sparkline 消费的扁平数值采样点。 */
export interface MetricsChartPoint {
  [key: string]: number | string;
  timestamp: number;
  time: string;
  qps: number;
  activeRequests: number;
  wsActiveConnections: number;
  cpuPercent: number;
  memoryPercent: number;
  fdPercent: number;
  /** 截至当前采样时刻的滚动窗口错误率（%） */
  errorRate: number;
  /** 截至当前采样时刻的滚动窗口平均耗时（ms） */
  avgLatencyMs: number;
  /** 截至当前采样时刻启动以来累计请求总数 */
  cumulativeRequests: number;
}

export interface MetricsWindowSummary {
  anchorTimestamp: number;
  windowMs: number;
  collectedMs: number;
  complete: boolean;
  totalRequests: number;
  successRequests: number;
  clientErrorRequests: number;
  serverErrorRequests: number;
  otherRequests: number;
  /** (4xx + 5xx) / 总请求数；无样本时为 null */
  errorRatePercent: number | null;
  /** 5xx / 总请求数；用于决定错误率状态色，无样本时为 null */
  serverErrorRatePercent: number | null;
  durationCount: number;
  avgLatencyMs: number | null;
  upstreamErrors: ErrorTypeSummary[];
  upstreamErrorTotal: number;
  shortCircuits: ShortCircuitSummary[];
  shortCircuitTotal: number;
  routeMatchFailures: number;
  configRebuildFailures: number;
}

export interface CounterSnapshot {
  requestsByClass: StatusClassCounts;
  upstreamErrorsByType: Record<string, number>;
  shortCircuitsByPlugin: Record<string, number>;
  durationCount: number;
  durationSumSeconds: number;
  routeMatchFailures: number;
  configRebuildFailures: number;
  cpuSecondsTotal: number;
}

export interface CounterDelta {
  requestsByClass: StatusClassCounts;
  upstreamErrorsByType: Record<string, number>;
  shortCircuitsByPlugin: Record<string, number>;
  durationCount: number;
  durationSumSeconds: number;
  routeMatchFailures: number;
  configRebuildFailures: number;
  cpuSecondsDelta: number;
  /** 是否检测到计数器回退并已按重置处理 */
  counterReset: boolean;
}

export interface BuildMetricsSampleInput {
  timestampMs: number;
  time: string;
  metrics: SystemMetrics;
  counters: CounterSnapshot;
  previousCounters: CounterSnapshot | null;
  elapsedMs: number;
  cpuCores: number;
}

const UPSTREAM_ERROR_LABELS: Record<string, string> = {
  connect_upstream_failed: '上游连接失败',
  upstream_timeout: '上游超时',
  no_available_instance: '无可用实例',
  internal_error: '网关内部错误',
};

function safeNonNegative(value: unknown): number {
  const num = typeof value === 'number' ? value : Number(value);
  return Number.isFinite(num) && num > 0 ? num : 0;
}

export function createStatusClassCounts(): StatusClassCounts {
  return { success: 0, clientError: 0, serverError: 0, other: 0 };
}

function totalRequestsOfClasses(classes: StatusClassCounts): number {
  return classes.success + classes.clientError + classes.serverError + classes.other;
}

function sumRecord(record: Record<string, number>): number {
  let total = 0;
  for (const value of Object.values(record)) {
    total += value;
  }
  return total;
}

/** 将 HTTP 状态码分类：2xx/3xx 成功、4xx 客户端错误、5xx 服务端错误，其余单列。 */
export function classifyHttpStatus(status: string): StatusClass {
  const trimmed = (status ?? '').trim();
  if (trimmed.startsWith('2') || trimmed.startsWith('3')) {
    return 'success';
  }
  if (trimmed.startsWith('4')) {
    return 'clientError';
  }
  if (trimmed.startsWith('5')) {
    return 'serverError';
  }
  return 'other';
}

/** 将后端上游错误类型映射为中文名称，未知类型保留原始标识。 */
export function formatUpstreamErrorLabel(errorType: string): string {
  const key = (errorType ?? '').trim();
  if (!key) {
    return '未知错误';
  }
  return UPSTREAM_ERROR_LABELS[key] ?? key;
}

/** 提取当前快照的各累计计数器，作为差分基线。 */
export function extractCounterSnapshot(metrics: SystemMetrics): CounterSnapshot {
  const requestsByClass = createStatusClassCounts();
  for (const item of metrics.requestsTotal ?? []) {
    requestsByClass[classifyHttpStatus(item.status)] += safeNonNegative(item.value);
  }
  const upstreamErrorsByType: Record<string, number> = {};
  for (const item of metrics.upstreamErrors ?? []) {
    const key = (item.errorType ?? '').trim() || 'unknown';
    upstreamErrorsByType[key] = (upstreamErrorsByType[key] ?? 0) + safeNonNegative(item.value);
  }
  const shortCircuitsByPlugin: Record<string, number> = {};
  for (const item of metrics.pluginShortCircuits ?? []) {
    const key = (item.plugin ?? '').trim() || '未知插件';
    shortCircuitsByPlugin[key] = (shortCircuitsByPlugin[key] ?? 0) + safeNonNegative(item.value);
  }
  let durationCount = 0;
  let durationSumSeconds = 0;
  for (const item of metrics.requestDuration ?? []) {
    durationCount += safeNonNegative(item.count);
    durationSumSeconds += safeNonNegative(item.sum);
  }
  return {
    requestsByClass,
    upstreamErrorsByType,
    shortCircuitsByPlugin,
    durationCount,
    durationSumSeconds,
    routeMatchFailures: safeNonNegative(metrics.routeMatchFailures),
    configRebuildFailures: safeNonNegative(metrics.configRebuildFailures),
    cpuSecondsTotal: safeNonNegative(metrics.cpuSecondsTotal),
  };
}

export function createZeroCounterDelta(): CounterDelta {
  return {
    requestsByClass: createStatusClassCounts(),
    upstreamErrorsByType: {},
    shortCircuitsByPlugin: {},
    durationCount: 0,
    durationSumSeconds: 0,
    routeMatchFailures: 0,
    configRebuildFailures: 0,
    cpuSecondsDelta: 0,
    counterReset: false,
  };
}

function isCounterReset(previous: CounterSnapshot, current: CounterSnapshot): boolean {
  return (
    totalRequestsOfClasses(current.requestsByClass) <
      totalRequestsOfClasses(previous.requestsByClass) ||
    current.durationCount < previous.durationCount ||
    current.durationSumSeconds < previous.durationSumSeconds - 1e-9 ||
    current.routeMatchFailures < previous.routeMatchFailures ||
    current.configRebuildFailures < previous.configRebuildFailures ||
    current.cpuSecondsTotal < previous.cpuSecondsTotal - 1e-9
  );
}

function diffRecord(
  previous: Record<string, number>,
  current: Record<string, number>
): Record<string, number> {
  const result: Record<string, number> = {};
  for (const [key, value] of Object.entries(current)) {
    const delta = value - (previous[key] ?? 0);
    if (delta > 0) {
      result[key] = delta;
    }
  }
  return result;
}

/** 计算两次累计计数器快照之间的增量；检测到计数回退时返回零增量并标记重置。 */
export function computeCounterDelta(
  previous: CounterSnapshot,
  current: CounterSnapshot
): CounterDelta {
  if (isCounterReset(previous, current)) {
    return { ...createZeroCounterDelta(), counterReset: true };
  }
  const prevClasses = previous.requestsByClass;
  const currClasses = current.requestsByClass;
  return {
    requestsByClass: {
      success: Math.max(0, currClasses.success - prevClasses.success),
      clientError: Math.max(0, currClasses.clientError - prevClasses.clientError),
      serverError: Math.max(0, currClasses.serverError - prevClasses.serverError),
      other: Math.max(0, currClasses.other - prevClasses.other),
    },
    upstreamErrorsByType: diffRecord(
      previous.upstreamErrorsByType,
      current.upstreamErrorsByType
    ),
    shortCircuitsByPlugin: diffRecord(
      previous.shortCircuitsByPlugin,
      current.shortCircuitsByPlugin
    ),
    durationCount: Math.max(0, current.durationCount - previous.durationCount),
    durationSumSeconds: Math.max(0, current.durationSumSeconds - previous.durationSumSeconds),
    routeMatchFailures: Math.max(0, current.routeMatchFailures - previous.routeMatchFailures),
    configRebuildFailures: Math.max(
      0,
      current.configRebuildFailures - previous.configRebuildFailures
    ),
    cpuSecondsDelta: Math.max(0, current.cpuSecondsTotal - previous.cpuSecondsTotal),
    counterReset: false,
  };
}

export function computeCpuUsage(
  cpuSecondsDelta: number,
  elapsedMs: number,
  cpuCores: number
): { perCorePercent: number; overallPercent: number | null } {
  const validElapsed = Number.isFinite(elapsedMs) && elapsedMs > 0;
  const perCorePercent = validElapsed
    ? Math.max(0, (safeNonNegative(cpuSecondsDelta) / (elapsedMs / 1000)) * 100)
    : 0;
  const overallPercent =
    Number.isFinite(cpuCores) && cpuCores > 0
      ? Math.min(100, perCorePercent / cpuCores)
      : null;
  return { perCorePercent, overallPercent };
}

export function computeMemoryPercent(
  residentBytes: number,
  totalBytes: number
): number | null {
  if (
    !Number.isFinite(residentBytes) ||
    residentBytes < 0 ||
    !Number.isFinite(totalBytes) ||
    totalBytes <= 0
  ) {
    return null;
  }
  return Math.min(100, Math.max(0, (residentBytes / totalBytes) * 100));
}

export function computeFdUsagePercent(openFds: number, maxFds: number): number | null {
  if (
    !Number.isFinite(openFds) ||
    openFds < 0 ||
    !Number.isFinite(maxFds) ||
    maxFds <= 0
  ) {
    return null;
  }
  return Math.min(100, (openFds / maxFds) * 100);
}

/** 根据当前快照与上一基线构造带区间增量的采样点；首帧仅建立基线。 */
export function buildMetricsSample(input: BuildMetricsSampleInput): MetricsSample {
  const {
    timestampMs,
    time,
    metrics,
    counters,
    previousCounters,
    elapsedMs,
    cpuCores,
  } = input;
  const hasPrevious =
    previousCounters !== null && Number.isFinite(elapsedMs) && elapsedMs > 0;
  const delta = hasPrevious
    ? computeCounterDelta(previousCounters, counters)
    : createZeroCounterDelta();
  const elapsedSeconds = hasPrevious ? elapsedMs / 1000 : 0;
  const intervalRequests = totalRequestsOfClasses(delta.requestsByClass);
  const qps = elapsedSeconds > 0 ? intervalRequests / elapsedSeconds : 0;
  const cpu = hasPrevious
    ? computeCpuUsage(delta.cpuSecondsDelta, elapsedMs, cpuCores)
    : { perCorePercent: 0, overallPercent: cpuCores > 0 ? 0 : null };
  const memoryBytes = safeNonNegative(metrics.memoryResidentBytes);
  const totalMemoryBytes = safeNonNegative(metrics.systemMemoryTotalBytes ?? 0);
  const openFds = safeNonNegative(metrics.openFds);
  const maxFds = safeNonNegative(metrics.maxFds);
  return {
    timestamp: timestampMs,
    time,
    qps,
    activeRequests: safeNonNegative(metrics.activeRequests),
    wsActiveConnections: safeNonNegative(metrics.wsActiveConnections),
    cpuPerCorePercent: cpu.perCorePercent,
    cpuOverallPercent: cpu.overallPercent,
    memoryPercent: computeMemoryPercent(memoryBytes, totalMemoryBytes),
    fdUsagePercent: computeFdUsagePercent(openFds, maxFds),
    requestDeltas: delta.requestsByClass,
    upstreamErrorDeltas: delta.upstreamErrorsByType,
    shortCircuitDeltas: delta.shortCircuitsByPlugin,
    durationCountDelta: delta.durationCount,
    durationSumDeltaSeconds: delta.durationSumSeconds,
    routeMatchFailuresDelta: delta.routeMatchFailures,
    configRebuildFailuresDelta: delta.configRebuildFailures,
    cumulativeRequests: totalRequestsOfClasses(counters.requestsByClass),
  };
}

/** 按时间戳裁剪窗口外的历史采样点，并限制最大保留数量。 */
export function pruneSamples(
  samples: MetricsSample[],
  anchorMs: number,
  windowMs: number
): MetricsSample[] {
  const span = Number.isFinite(windowMs) && windowMs > 0 ? windowMs : METRICS_WINDOW_MS;
  const cutoff = anchorMs - span;
  const kept = samples.filter((sample) => sample.timestamp >= cutoff);
  if (kept.length <= MAX_HISTORY_SAMPLES) {
    return kept;
  }
  return kept.slice(kept.length - MAX_HISTORY_SAMPLES);
}

export function appendSample(
  samples: MetricsSample[],
  sample: MetricsSample,
  windowMs: number
): MetricsSample[] {
  return pruneSamples([...samples, sample], sample.timestamp, windowMs);
}

interface WindowTotals {
  requestCounts: StatusClassCounts;
  durationCount: number;
  durationSumSeconds: number;
  upstream: Record<string, number>;
  shortCircuits: Record<string, number>;
  routeMatchFailures: number;
  configRebuildFailures: number;
}

function aggregateWindowTotals(samples: MetricsSample[]): WindowTotals {
  const totals: WindowTotals = {
    requestCounts: createStatusClassCounts(),
    durationCount: 0,
    durationSumSeconds: 0,
    upstream: {},
    shortCircuits: {},
    routeMatchFailures: 0,
    configRebuildFailures: 0,
  };
  for (const sample of samples) {
    totals.requestCounts.success += sample.requestDeltas.success;
    totals.requestCounts.clientError += sample.requestDeltas.clientError;
    totals.requestCounts.serverError += sample.requestDeltas.serverError;
    totals.requestCounts.other += sample.requestDeltas.other;
    totals.durationCount += sample.durationCountDelta;
    totals.durationSumSeconds += sample.durationSumDeltaSeconds;
    for (const [type, value] of Object.entries(sample.upstreamErrorDeltas)) {
      totals.upstream[type] = (totals.upstream[type] ?? 0) + value;
    }
    for (const [plugin, value] of Object.entries(sample.shortCircuitDeltas)) {
      totals.shortCircuits[plugin] = (totals.shortCircuits[plugin] ?? 0) + value;
    }
    totals.routeMatchFailures += sample.routeMatchFailuresDelta;
    totals.configRebuildFailures += sample.configRebuildFailuresDelta;
  }
  return totals;
}

export interface SummarizeWindowOptions {
  windowMs?: number;
  anchorMs?: number;
  collectionStartMs?: number;
}

/** 汇总时间窗内的请求分类、错误率、平均耗时与异常明细。 */
export function summarizeMetricsWindow(
  samples: MetricsSample[],
  options: SummarizeWindowOptions = {}
): MetricsWindowSummary {
  const windowMs =
    Number.isFinite(options.windowMs) && (options.windowMs ?? 0) > 0
      ? (options.windowMs as number)
      : METRICS_WINDOW_MS;
  const lastSample = samples[samples.length - 1];
  const anchor = options.anchorMs ?? lastSample?.timestamp ?? 0;
  const inWindow = samples.filter(
    (sample) => sample.timestamp >= anchor - windowMs && sample.timestamp <= anchor
  );
  const totals = aggregateWindowTotals(inWindow);
  const totalRequests = totalRequestsOfClasses(totals.requestCounts);
  const errorRequests = totals.requestCounts.clientError + totals.requestCounts.serverError;
  const startMs = options.collectionStartMs ?? samples[0]?.timestamp ?? anchor;
  const collectedMs = samples.length > 0 ? Math.min(windowMs, Math.max(0, anchor - startMs)) : 0;
  const upstreamErrors = Object.entries(totals.upstream)
    .filter(([, value]) => value > 0)
    .map(([type, value]) => ({ type, label: formatUpstreamErrorLabel(type), value }))
    .sort((left, right) => right.value - left.value);
  const shortCircuits = Object.entries(totals.shortCircuits)
    .filter(([, value]) => value > 0)
    .map(([plugin, value]) => ({ plugin, value }))
    .sort((left, right) => right.value - left.value);
  return {
    anchorTimestamp: anchor,
    windowMs,
    collectedMs: Math.round(collectedMs),
    complete: samples.length > 0 && anchor - startMs >= windowMs,
    totalRequests,
    successRequests: totals.requestCounts.success,
    clientErrorRequests: totals.requestCounts.clientError,
    serverErrorRequests: totals.requestCounts.serverError,
    otherRequests: totals.requestCounts.other,
    errorRatePercent: totalRequests > 0 ? (errorRequests / totalRequests) * 100 : null,
    serverErrorRatePercent:
      totalRequests > 0 ? (totals.requestCounts.serverError / totalRequests) * 100 : null,
    durationCount: totals.durationCount,
    avgLatencyMs:
      totals.durationCount > 0
        ? (totals.durationSumSeconds / totals.durationCount) * 1000
        : null,
    upstreamErrors,
    upstreamErrorTotal: sumRecord(totals.upstream),
    shortCircuits,
    shortCircuitTotal: sumRecord(totals.shortCircuits),
    routeMatchFailures: totals.routeMatchFailures,
    configRebuildFailures: totals.configRebuildFailures,
  };
}

/**
 * 生成趋势图与 sparkline 使用的滚动数值序列。
 *
 * 每个点的错误率与平均耗时均按该点时刻向前回溯一个完整 windowMs 的采样增量计算，
 * 与面板主数值口径一致；窗口未满时自然覆盖已采集的全部区间。
 */
export function buildChartHistory(
  samples: MetricsSample[],
  windowMs: number = METRICS_WINDOW_MS
): MetricsChartPoint[] {
  const span = Number.isFinite(windowMs) && windowMs > 0 ? windowMs : METRICS_WINDOW_MS;
  const result: MetricsChartPoint[] = [];
  for (let index = 0; index < samples.length; index += 1) {
    const sample = samples[index];
    const cutoff = sample.timestamp - span;
    const windowSamples = samples.slice(0, index + 1).filter((item) => item.timestamp >= cutoff);
    const totals = aggregateWindowTotals(windowSamples);
    const totalRequests = totalRequestsOfClasses(totals.requestCounts);
    const errorRequests = totals.requestCounts.clientError + totals.requestCounts.serverError;
    result.push({
      timestamp: sample.timestamp,
      time: sample.time,
      qps: sample.qps,
      activeRequests: sample.activeRequests,
      wsActiveConnections: sample.wsActiveConnections,
      cpuPercent: sample.cpuOverallPercent ?? 0,
      memoryPercent: sample.memoryPercent ?? 0,
      fdPercent: sample.fdUsagePercent ?? 0,
      errorRate: totalRequests > 0 ? (errorRequests / totalRequests) * 100 : 0,
      avgLatencyMs:
        totals.durationCount > 0
          ? (totals.durationSumSeconds / totals.durationCount) * 1000
          : 0,
      cumulativeRequests: sample.cumulativeRequests,
    });
  }
  return result;
}

/** 将窗口已采集时长格式化为“近 5 分钟 / 近 N 秒 / 等待采样”文案。 */
export function formatWindowLabel(
  collectedMs: number,
  complete: boolean,
  windowMs: number = METRICS_WINDOW_MS
): string {
  if (complete) {
    const minutes = Math.floor(windowMs / 60000);
    if (minutes >= 1 && windowMs % 60000 === 0) {
      return `近 ${minutes} 分钟`;
    }
    return `近 ${Math.round(windowMs / 1000)} 秒`;
  }
  if (!Number.isFinite(collectedMs) || collectedMs <= 0) {
    return '当前';
  }
  const totalSeconds = Math.floor(collectedMs / 1000);
  if (totalSeconds < 1) {
    return '近 1 秒';
  }
  if (totalSeconds < 60) {
    return `近 ${totalSeconds} 秒`;
  }
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return seconds === 0 ? `近 ${minutes} 分钟` : `近 ${minutes} 分 ${seconds} 秒`;
}

/** 服务端错误率状态判定：5xx 占比 ≥1% 提醒，≥5% 告警。 */
export function resolveErrorStatus(serverErrorRatePercent: number | null): MetricStatus {
  if (serverErrorRatePercent === null || !Number.isFinite(serverErrorRatePercent)) {
    return 'normal';
  }
  if (serverErrorRatePercent >= 5) {
    return 'danger';
  }
  if (serverErrorRatePercent >= 1) {
    return 'warning';
  }
  return 'normal';
}

/** 资源利用率状态判定：按调用方传入的提醒与告警阈值比较。 */
export function resolveUtilizationStatus(
  percent: number | null,
  warningPercent: number,
  dangerPercent: number
): MetricStatus {
  if (percent === null || !Number.isFinite(percent)) {
    return 'normal';
  }
  if (percent >= dangerPercent) {
    return 'danger';
  }
  if (percent >= warningPercent) {
    return 'warning';
  }
  return 'normal';
}

/** 由最新快照与采样点构造当前指标视图，供面板卡片直接消费。 */
export function buildCurrentState(
  metrics: SystemMetrics | null,
  latestSample: MetricsSample | null
): MetricsCurrentState {
  if (!metrics) {
    return {
      qps: 0,
      activeRequests: 0,
      wsActiveConnections: 0,
      cpuPerCorePercent: 0,
      cpuOverallPercent: null,
      cpuCores: 0,
      memoryBytes: 0,
      memoryPercent: null,
      systemMemoryTotalBytes: 0,
      openFds: 0,
      maxFds: 0,
      fdUsagePercent: null,
      routesCount: 0,
      cumulativeRequestCounts: createStatusClassCounts(),
      cumulativeConfigRebuildFailures: 0,
    };
  }
  const counters = extractCounterSnapshot(metrics);
  const cpuCores = safeNonNegative(metrics.cpuCores ?? 0);
  const memoryBytes = safeNonNegative(metrics.memoryResidentBytes);
  const systemMemoryTotalBytes = safeNonNegative(metrics.systemMemoryTotalBytes ?? 0);
  const openFds = safeNonNegative(metrics.openFds);
  const maxFds = safeNonNegative(metrics.maxFds);
  return {
    qps: latestSample?.qps ?? 0,
    activeRequests: safeNonNegative(metrics.activeRequests),
    wsActiveConnections: safeNonNegative(metrics.wsActiveConnections),
    cpuPerCorePercent: latestSample?.cpuPerCorePercent ?? 0,
    cpuOverallPercent:
      cpuCores > 0 ? (latestSample?.cpuOverallPercent ?? 0) : null,
    cpuCores,
    memoryBytes,
    memoryPercent: computeMemoryPercent(memoryBytes, systemMemoryTotalBytes),
    systemMemoryTotalBytes,
    openFds,
    maxFds,
    fdUsagePercent: computeFdUsagePercent(openFds, maxFds),
    routesCount: safeNonNegative(metrics.routesCount),
    cumulativeRequestCounts: counters.requestsByClass,
    cumulativeConfigRebuildFailures: safeNonNegative(metrics.configRebuildFailures),
  };
}
