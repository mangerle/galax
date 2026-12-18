<template>
  <!-- 运行态查询目标选择器：在最近在线节点、指定节点与集群聚合视图之间切换 -->
  <div class="node-selector">
    <a-select
      :value="nodeStore.selectedNodeId"
      size="small"
      class="node-select"
      aria-label="运行态查询目标节点"
      :loading="nodeStore.loading"
      @change="handleNodeChange"
    >
      <a-select-option value="auto">自动（最近在线节点）</a-select-option>
      <a-select-option value="cluster">集群总览（聚合在线节点）</a-select-option>
      <a-select-option
        v-for="node in nodeStore.nodes"
        :key="node.nodeId"
        :value="node.nodeId"
      >
        {{ node.online ? '在线' : '离线' }} · {{ node.nodeId }}
      </a-select-option>
    </a-select>
  </div>
</template>

<script lang="ts" setup>
import { useNodeStore } from '../../stores/node';

const nodeStore = useNodeStore();

const handleNodeChange = (value: unknown) => {
  if (typeof value === 'string') {
    nodeStore.setSelected(value);
  }
};
</script>

<style scoped>
.node-selector {
  display: flex;
  align-items: center;
  flex-shrink: 1;
  min-width: 0;
}

.node-select {
  width: clamp(140px, 22vw, 230px);
  max-width: 100%;
}
</style>
