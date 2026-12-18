/** 监控指标纯计算工具。 */

/**
 * 根据两次累计计数与时间差计算速率（单位：计数/秒）。
 *
 * 计数回退（进程重启/计数器重置）时返回 0；输入非法或时间差非正时返回 null，
 * 调用方应保持上一有效采样值而非写入异常抖动。
 */
export function calculateRate(
  currentTotal: number,
  previousTotal: number,
  elapsedMs: number
): number | null {
  if (
    !Number.isFinite(currentTotal) ||
    !Number.isFinite(previousTotal) ||
    !Number.isFinite(elapsedMs) ||
    elapsedMs <= 0
  ) {
    return null;
  }
  const diff = currentTotal - previousTotal;
  if (diff < 0) {
    return 0;
  }
  return diff / (elapsedMs / 1000);
}

/**
 * 将字节数格式化为易读内存容量文本。
 *
 * 传入非正数或非法值时返回空字符串，调用方据此隐藏“总容量”信息而不展示 0 B。
 */
export function formatMemorySize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return '';
  }
  const gb = bytes / 1024 ** 3;
  if (gb >= 1) {
    return `${gb.toFixed(1)} GB`;
  }
  const mb = bytes / 1024 ** 2;
  if (mb >= 1) {
    return `${mb.toFixed(1)} MB`;
  }
  return `${(bytes / 1024).toFixed(1)} KB`;
}

/**
 * 格式化使用率百分比，极小占比保留 3 位小数避免被四舍五入成 0.0%。
 *
 * 相比固定截断为“<0.1%”，能更直观地反映 FD 等极低占用指标的真实水位。
 */
export function formatUsagePercent(percent: number): string {
  if (!Number.isFinite(percent) || percent <= 0) {
    return '0%';
  }
  if (percent < 0.01) {
    return `${percent.toFixed(3)}%`;
  }
  if (percent < 1) {
    return `${percent.toFixed(2)}%`;
  }
  return `${percent.toFixed(1)}%`;
}

/** 将计数格式化为带千分位的本地化整数文本，非法值与负数回退为 0。 */
export function formatCount(value: number): string {
  if (!Number.isFinite(value) || value <= 0) {
    return '0';
  }
  return Math.trunc(value).toLocaleString('zh-CN');
}

/**
 * 将百分比格式化为不带百分号的数字文本，便于主数值与单位分字号展示。
 *
 * null 表示无有效样本，返回破折号；极小占比保留更多小数位，避免显示成 0.0。
 */
export function formatPercentNumber(percent: number | null | undefined): string {
  if (percent === null || percent === undefined || !Number.isFinite(percent)) {
    return '—';
  }
  if (percent <= 0) {
    return '0.0';
  }
  if (percent < 0.01) {
    return percent.toFixed(3);
  }
  if (percent < 1) {
    return percent.toFixed(2);
  }
  return percent.toFixed(1);
}

/** 将字节数拆分为数值与单位，用于主数值与单位分字号展示。 */
export function formatMemoryParts(bytes: number | null | undefined): {
  value: string;
  unit: string;
} {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes <= 0) {
    return { value: '0.0', unit: 'MB' };
  }
  const gb = bytes / 1024 ** 3;
  if (gb >= 1) {
    return { value: gb.toFixed(2), unit: 'GB' };
  }
  const mb = bytes / 1024 ** 2;
  if (mb >= 1) {
    return { value: mb.toFixed(1), unit: 'MB' };
  }
  return { value: (bytes / 1024).toFixed(1), unit: 'KB' };
}

/** 格式化平均耗时文本与单位，无样本时返回破折号而非 0 ms。 */
export function formatLatencyMs(ms: number | null | undefined): {
  value: string;
  unit: string;
} {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms < 0) {
    return { value: '—', unit: '' };
  }
  if (ms >= 1000) {
    return { value: (ms / 1000).toFixed(2), unit: 's' };
  }
  if (ms < 10) {
    return { value: ms.toFixed(1), unit: 'ms' };
  }
  return { value: Math.round(ms).toLocaleString('zh-CN'), unit: 'ms' };
}
