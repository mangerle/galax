import type { ServiceInstanceSummary } from '../types/console.ts';

/** 实例健康摘要的语义色调，与 StatusTag 的 tone 契约保持一致。 */
export type InstanceHealthTone = 'success' | 'warning' | 'danger' | 'neutral';

/** 服务实例健康概况。 */
export interface InstanceHealthSummary {
  text: string;
  tone: InstanceHealthTone;
}

/**
 * 汇总服务实例健康概况，供列表主表以一列展示「健康数/总数」与语义色。
 * 无实例时返回中性状态，避免被误判为故障。
 */
export function summarizeInstanceHealth(
  instances: ServiceInstanceSummary[] | undefined
): InstanceHealthSummary {
  const list = instances ?? [];
  const total = list.length;
  if (total === 0) {
    return { text: '无实例', tone: 'neutral' };
  }
  const healthy = list.filter((item) => item.healthy).length;
  if (healthy === total) {
    return { text: `${healthy}/${total} 健康`, tone: 'success' };
  }
  if (healthy === 0) {
    return { text: `0/${total} 健康`, tone: 'danger' };
  }
  return { text: `${healthy}/${total} 健康`, tone: 'warning' };
}
