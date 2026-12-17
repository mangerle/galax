/** 趋势图坐标轴刻度纯计算工具。 */

export interface ChartAxisTick {
  /** 相对绘图区顶部到低部的百分比位置（0 为最大值，100 为 0）。 */
  position: number;
  value: number;
  /** 展示文案，顶部刻度追加单位提示。 */
  label: string;
  isTop: boolean;
}

/** 将刻度数值格式化为紧凑文本，避免轴标签过长。 */
export function formatAxisValue(value: number): string {
  const abs = Math.abs(value);
  if (abs >= 100) {
    return Math.round(value).toString();
  }
  if (abs >= 10) {
    return Number.isInteger(value) ? value.toString() : value.toFixed(1);
  }
  return Number(value.toFixed(1)).toString();
}

/**
 * 生成从最大值到 0 的等分刻度列表。
 *
 * 合法最大值必须为正有限数，否则回退为 1，避免除零或 NaN 刻度。
 */
export function buildAxisTicks(maxValue: number, unit?: string, divisions = 4): ChartAxisTick[] {
  const safeMax = Number.isFinite(maxValue) && maxValue > 0 ? maxValue : 1;
  const safeDivisions = Number.isInteger(divisions) && divisions > 0 ? divisions : 4;
  const ticks: ChartAxisTick[] = [];
  for (let index = 0; index <= safeDivisions; index += 1) {
    const ratio = index / safeDivisions;
    const value = safeMax * (1 - ratio);
    const baseLabel = formatAxisValue(value);
    const isTop = index === 0;
    ticks.push({
      position: ratio * 100,
      value,
      label: isTop && unit ? `${baseLabel} ${unit}` : baseLabel,
      isTop,
    });
  }
  return ticks;
}
