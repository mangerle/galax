import { defineStore } from 'pinia';
import { ref } from 'vue';
import { nodeApi } from '../api/console';
import type { NodeOption } from '../types/console';

/**
 * 运行态查询目标选择状态。
 *
 * 选择值持久化到 localStorage（`auto` 最近在线节点 / `cluster` 集群聚合 / 具体 nodeId），
 * 请求拦截器在运行态 GET 请求上附带 `node_id` 参数；布局通过 router-view key 触发页面重新加载。
 */
export const useNodeStore = defineStore('node', () => {
  const selectedNodeId = ref(localStorage.getItem('selectedNodeId') || 'auto');
  const nodes = ref<NodeOption[]>([]);
  const consoleMode = ref<'embedded' | 'standalone' | ''>('');
  const loading = ref(false);

  function setSelected(nodeId: string): void {
    selectedNodeId.value = nodeId;
    localStorage.setItem('selectedNodeId', nodeId);
  }

  async function fetchNodes(): Promise<void> {
    loading.value = true;
    try {
      const response = await nodeApi.listOptions();
      consoleMode.value = response.mode;
      nodes.value = response.nodes;
      if (response.mode === 'embedded') {
        // 嵌入式控制台只能查询本节点运行态，清理跨节点选择并回退自动模式。
        if (localStorage.getItem('selectedNodeId')) {
          localStorage.removeItem('selectedNodeId');
        }
        selectedNodeId.value = 'auto';
        return;
      }
      // 选中的具体节点已不存在时回退到自动选择，避免页面持续报错。
      if (
        selectedNodeId.value !== 'auto' &&
        selectedNodeId.value !== 'cluster' &&
        !nodes.value.some((node) => node.nodeId === selectedNodeId.value)
      ) {
        setSelected('auto');
      }
    } catch {
      // 节点列表属于增强能力，获取失败时保持当前选择并静默降级。
    } finally {
      loading.value = false;
    }
  }

  return { selectedNodeId, nodes, consoleMode, loading, setSelected, fetchNodes };
});
