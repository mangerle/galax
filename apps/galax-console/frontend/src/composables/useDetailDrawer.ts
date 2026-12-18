import { ref, shallowRef } from 'vue';

/**
 * 列表详情抽屉状态管理。
 *
 * 设计取舍：关闭时保留当前记录而不是立即置空，避免抽屉退场动画期间内容闪空；
 * 记录使用 shallowRef，详情抽屉只读渲染不需要深层响应式代理。
 */
export function useDetailDrawer<T>() {
  const detailOpen = ref(false);
  const detailRecord = shallowRef<T | null>(null);

  function openDetail(record: T): void {
    detailRecord.value = record;
    detailOpen.value = true;
  }

  function closeDetail(): void {
    detailOpen.value = false;
  }

  return { detailOpen, detailRecord, openDetail, closeDetail };
}
