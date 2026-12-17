<template>
  <a-popover trigger="click" placement="bottomRight">
    <template #title>{{ summaryMessage }}</template>
    <template #content>
      <div class="status-popover">
        <div class="popover-toolbar">
          <span class="popover-hint">节点配置发布与生效详情</span>
          <a-button
            type="link"
            size="small"
            :disabled="!hasCopyableContent"
            @click="copyStatusDetail"
          >
            <template #icon><CopyOutlined /></template>
            复制详情
          </a-button>
        </div>
        <div class="status-scroll">
          <div v-if="store.queryError" class="failure-detail">{{ store.queryError }}</div>
          <div v-else-if="lines.length === 0" class="muted">暂无在线网关节点</div>
          <div v-for="line in lines" :key="line.nodeId" class="status-line">
            <div>{{ line.headline }}</div>
            <div v-if="line.failure" class="failure-detail">{{ line.failure }}</div>
          </div>
        </div>
      </div>
    </template>
    <button
      type="button"
      class="config-status-indicator"
      :class="`level-${alertLevel}`"
      :aria-label="`${summaryMessage}，点击查看节点配置生效详情`"
      :title="summaryMessage"
    >
      <a-badge :status="badgeStatus" />
      <span class="status-label">{{ shortState }}</span>
    </button>
  </a-popover>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { message } from 'ant-design-vue';
import { CopyOutlined } from '@ant-design/icons-vue';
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
const hasCopyableContent = computed(() => Boolean(store.queryError) || lines.value.length > 0);
const copyText = computed(() => {
  const sections: string[] = [summaryMessage.value];
  if (store.queryError) {
    sections.push(`查询错误：${store.queryError}`);
  }
  for (const line of lines.value) {
    sections.push(`${line.headline}${line.failure ? `\n${line.failure}` : ''}`);
  }
  return sections.join('\n');
});

async function copyStatusDetail(): Promise<void> {
  if (!navigator.clipboard) {
    message.warning('当前浏览器环境不支持自动复制，请手动选择文本复制');
    return;
  }
  try {
    await navigator.clipboard.writeText(copyText.value);
    message.success('已复制状态详情');
  } catch {
    message.error('复制失败，请手动选择文本复制');
  }
}
</script>

<style scoped>
.config-status-indicator {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 32px;
  padding: 0 10px;
  border: none;
  border-radius: 16px;
  background: transparent;
  font: inherit;
  font-size: 13px;
  cursor: pointer;
  user-select: none;
  transition: background-color 0.2s ease-in-out;
}

.config-status-indicator:hover {
  background-color: rgba(0, 0, 0, 0.04);
}

.config-status-indicator:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.config-status-indicator.level-error {
  color: var(--color-danger-text);
}

.config-status-indicator.level-warning {
  color: #d46b08;
}

.config-status-indicator.level-success {
  color: var(--color-text);
}

.status-popover {
  width: min(680px, calc(100vw - 48px));
  display: flex;
  flex-direction: column;
  gap: 8px;
  font-size: 12px;
  line-height: 1.6;
}

.popover-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding-bottom: 4px;
  border-bottom: 1px solid var(--color-border);
}

.popover-hint {
  color: var(--color-text-tertiary);
}

.status-scroll {
  max-height: min(60vh, 420px);
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding-right: 4px;
  user-select: text;
}

.status-line {
  word-break: break-word;
}

.failure-detail {
  color: var(--color-danger-text);
  font-weight: 500;
  word-break: break-word;
}

.muted {
  color: var(--color-text-tertiary);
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
