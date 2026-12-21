import { defineStore } from 'pinia';
import { ref } from 'vue';
import { nodeApi } from '../api/console';
import type { NodeOption } from '../types/console';

/** 虚拟节点选择值：自动挑选最近在线节点。 */
export const NODE_SELECT_AUTO = 'auto';
/** 虚拟节点选择值：集群聚合视图。 */
export const NODE_SELECT_CLUSTER = 'cluster';

/** 判断选择值是否指向某个具体网关节点 ID。 */
export function isConcreteNodeId(nodeId: string | null | undefined): nodeId is string {
  return Boolean(nodeId && nodeId !== NODE_SELECT_AUTO && nodeId !== NODE_SELECT_CLUSTER);
}

/**
 * 运行态查询目标选择状态。
 *
 * 选择值持久化到 localStorage（`auto` 最近在线节点 / `cluster` 集群聚合 / 具体 nodeId），
 * 请求拦截器在运行态 GET 请求上附带 `node_id` 参数；布局通过 router-view key 触发页面重新加载。
 */
export const useNodeStore = defineStore('node', () => {
  const selectedNodeId = ref(localStorage.getItem('selectedNodeId') || NODE_SELECT_AUTO);
  const nodes = ref<NodeOption[]>([]);
  const loading = ref(false);

  function setSelected(nodeId: string): void {
    selectedNodeId.value = nodeId;
    localStorage.setItem('selectedNodeId', nodeId);
  }

  async function fetchNodes(): Promise<void> {
    loading.value = true;
    try {
      const response = await nodeApi.listOptions();
      nodes.value = response.nodes;
      // 选中的具体节点已不存在时回退到自动选择，避免页面持续报错。
      if (
        isConcreteNodeId(selectedNodeId.value) &&
        !nodes.value.some((node) => node.nodeId === selectedNodeId.value)
      ) {
        setSelected(NODE_SELECT_AUTO);
      }
    } catch {
      // 节点列表属于增强能力，获取失败时保持当前选择并静默降级。
    } finally {
      loading.value = false;
    }
  }

  return { selectedNodeId, nodes, loading, setSelected, fetchNodes };
});
