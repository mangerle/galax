<template>
  <!-- 运行态查询目标选择器：仅独立部署控制台展示，嵌入式模式查询本节点运行态 -->
  <div v-if="nodeStore.consoleMode === 'standalone'" class="node-selector">
    <a-select
      :value="nodeStore.selectedNodeId"
      size="small"
      style="width: 230px"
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
}
</style>
