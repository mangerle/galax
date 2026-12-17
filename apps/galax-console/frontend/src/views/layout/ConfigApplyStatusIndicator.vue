<template>
  <a-popover trigger="click" placement="bottomRight">
    <template #title>{{ summaryMessage }}</template>
    <template #content>
      <div class="status-popover">
        <div v-if="store.queryError" class="failure-detail">{{ store.queryError }}</div>
        <div v-else-if="lines.length === 0" class="muted">暂无在线网关节点</div>
        <div v-for="line in lines" :key="line.nodeId" class="status-line">
          <div>{{ line.headline }}</div>
          <div v-if="line.failure" class="failure-detail">{{ line.failure }}</div>
        </div>
      </div>
    </template>
    <span class="config-status-indicator" :class="`level-${alertLevel}`">
      <a-badge :status="badgeStatus" />
      <span class="status-label">{{ shortState }}</span>
    </span>
  </a-popover>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { useConfigStatusStore } from '../../stores/configStatus';
import {
  buildNodeStatusLines,
  configAlertLevel,
  configShortState,
  configSummaryMessage,
} from '../../utils/configStatus';

const store = useConfigStatusStore();

const alertLevel = computed(() => configAlertLevel(store.report, store.queryError));
const summaryMessage = computed(() => configSummaryMessage(store.report, store.queryError));
const shortState = computed(() => configShortState(store.report, store.queryError));
const lines = computed(() => buildNodeStatusLines(store.report, store.queryError));
const badgeStatus = computed(() => {
  if (alertLevel.value === 'error') return 'error';
  if (alertLevel.value === 'warning') return 'warning';
  return 'success';
});
</script>

<style scoped>
.config-status-indicator {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 32px;
  padding: 0 10px;
  border-radius: 16px;
  font-size: 13px;
  cursor: pointer;
  user-select: none;
  transition: background-color 0.2s ease-in-out;
}

.config-status-indicator:hover {
  background-color: rgba(0, 0, 0, 0.04);
}

.config-status-indicator.level-error {
  color: #cf1322;
}

.config-status-indicator.level-warning {
  color: #d46b08;
}

.config-status-indicator.level-success {
  color: rgba(0, 0, 0, 0.65);
}

.status-popover {
  width: 680px;
  max-width: 70vw;
  display: flex;
  flex-direction: column;
  gap: 8px;
  font-size: 12px;
  line-height: 1.6;
}

.status-line {
  word-break: break-word;
}

.failure-detail {
  color: #cf1322;
  font-weight: 500;
}

.muted {
  color: rgba(0, 0, 0, 0.45);
}

@media (max-width: 768px) {
  .config-status-indicator {
    padding: 0 6px;
  }

  .status-label {
    display: none;
  }
}
</style>
