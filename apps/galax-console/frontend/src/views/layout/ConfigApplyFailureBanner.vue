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
import { useConfigStatusStore } from '../../stores/configStatus';
import {
  buildNodeStatusLines,
  configAlertLevel,
  configSummaryMessage,
} from '../../utils/configStatus';

const store = useConfigStatusStore();

const alertLevel = computed(() => configAlertLevel(store.report, store.queryError));
// 正常生效状态不占用内容区；仅异常（失败/同步中/查询失败/无在线节点）才展示告警横幅。
const visible = computed(() => store.loaded && alertLevel.value !== 'success');
const alertType = computed(() => (alertLevel.value === 'error' ? 'error' : 'warning'));
const summaryMessage = computed(() => configSummaryMessage(store.report, store.queryError));
const lines = computed(() => buildNodeStatusLines(store.report, store.queryError));
</script>

<style scoped>
.config-failure-banner {
  margin-bottom: 16px;
}

.status-lines {
  display: flex;
  flex-direction: column;
  gap: 4px;
  font-size: 12px;
  line-height: 1.6;
}

.status-line {
  word-break: break-word;
}

.failure-detail {
  color: var(--color-danger-text);
  font-weight: 500;
}
</style>
