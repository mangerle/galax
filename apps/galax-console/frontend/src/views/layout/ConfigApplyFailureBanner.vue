<template>
  <div v-if="visible" class="config-failure-banner">
    <a-alert
      :type="alertType"
      :show-icon="true"
      banner
      :message="summaryMessage"
    >
      <template #description>
        <div class="status-lines">
          <div v-if="store.queryError" class="failure-detail">{{ store.queryError }}</div>
          <div v-for="line in lines" :key="line.nodeId" class="status-line">
            <div>{{ line.headline }}</div>
            <div v-if="line.failure" class="failure-detail">{{ line.failure }}</div>
          </div>
        </div>
      </template>
    </a-alert>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { useConfigStatusView } from '../../composables/useConfigStatusView';

const { store, alertLevel, summaryMessage, lines } = useConfigStatusView();

// 正常生效与暂无在线节点等中性状态不占用内容区；仅真实异常（失败/同步中/查询失败）展示告警横幅。
const visible = computed(
  () => store.loaded && (alertLevel.value === 'error' || alertLevel.value === 'warning')
);
const alertType = computed(() => (alertLevel.value === 'error' ? 'error' : 'warning'));
</script>

<style scoped>
.config-failure-banner {
  margin-bottom: var(--space-4);
}

.status-lines {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: var(--font-size-xs);
  line-height: 1.6;
}

.status-line {
  word-break: break-word;
}

.failure-detail {
  font-weight: 500;
  color: var(--color-danger-text);
  word-break: break-word;
}
</style>
