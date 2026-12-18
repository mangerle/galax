import { watch } from 'vue';
import { useNodeStore } from '../stores/node';

/**
 * 监听运行态节点选择变化并触发数据重新加载。
 *
 * 页面不再通过 router-view key 整页重建来响应节点切换，从而保留筛选条件与滚动位置。
 */
export function useNodeChangeRefresh(reload: () => void | Promise<void>): void {
  const nodeStore = useNodeStore();
  watch(
    () => nodeStore.selectedNodeId,
    () => {
      void reload();
    }
  );
}
