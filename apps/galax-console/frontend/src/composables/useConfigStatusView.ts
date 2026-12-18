import { computed } from 'vue';
import { useConfigStatusStore } from '../stores/configStatus';

/**
 * 节点配置生效状态的派生视图模型。
 *
 * 派生结果缓存在共享 store 中，状态指示器与异常横幅复用同一份计算结果，
 * 避免各组件重复遍历节点列表。
 */
export function useConfigStatusView() {
  const store = useConfigStatusStore();

  const alertLevel = computed(() => store.alertLevel);
  const summaryMessage = computed(() => store.summaryMessage);
  const shortState = computed(() => store.shortState);
  const lines = computed(() => store.statusLines);
  const hasDetail = computed(() => Boolean(store.queryError) || lines.value.length > 0);

  return { store, alertLevel, summaryMessage, shortState, lines, hasDetail };
}
