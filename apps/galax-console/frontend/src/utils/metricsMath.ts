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
