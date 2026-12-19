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
            :disabled="!hasDetail"
            aria-live="polite"
            @click="copyStatusDetail"
          >
            <template #icon>
              <CheckOutlined v-if="copied" />
              <CopyOutlined v-else />
            </template>
            {{ copied ? '已复制' : '复制详情' }}
          </a-button>
        </div>
        <div class="status-scroll">
          <div v-if="store.queryError" class="failure-detail">{{ store.queryError }}</div>
          <div v-else-if="lines.length === 0" class="empty-block">
            <div class="muted">暂无在线网关节点</div>
            <div class="popover-hint">
              启动数据面网关并配置 console.url 指向本控制台后，节点会自动注册并展示配置生效状态。
            </div>
          </div>
          <div v-for="line in lines" :key="line.nodeId" class="status-node-card" :class="{ 'has-failure': Boolean(line.failure) }">
            <div class="status-node-head">
              <span class="status-node-dot" :class="{ 'is-error': Boolean(line.failure) }" aria-hidden="true"></span>
              <span class="status-node-headline">{{ line.headline }}</span>
            </div>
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
import { CheckOutlined, CopyOutlined } from '@ant-design/icons-vue';
import { useClipboard } from '../../composables/useClipboard';
import { useConfigStatusView } from '../../composables/useConfigStatusView';

const { store, alertLevel, summaryMessage, shortState, lines, hasDetail } =
  useConfigStatusView();
const { copy, copied } = useClipboard();

const badgeStatus = computed(() => {
  if (alertLevel.value === 'error') return 'error';
  if (alertLevel.value === 'warning') return 'warning';
  if (alertLevel.value === 'neutral') return 'default';
  return 'success';
});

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
  await copy(copyText.value);
}
</script>

<style scoped>
.config-status-indicator {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 32px;
  padding: 0 10px;
  font: inherit;
  font-size: var(--font-size-sm);
  color: var(--color-text);
  cursor: pointer;
  user-select: none;
  background: transparent;
  border: none;
  border-radius: var(--radius-pill);
  transition: background-color var(--transition-base);
}

.config-status-indicator:hover {
  background-color: var(--color-bg-hover);
}

.config-status-indicator:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.config-status-indicator.level-error {
  color: var(--color-danger-text);
}

.config-status-indicator.level-warning {
  color: var(--color-warning-text);
}

.config-status-indicator.level-success {
  color: var(--color-text);
}

.config-status-indicator.level-neutral {
  color: var(--color-text-tertiary);
}

.status-popover {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  width: min(680px, calc(100vw - 48px));
  font-size: var(--font-size-xs);
  line-height: 1.6;
}

.popover-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding-bottom: var(--space-1);
  border-bottom: 1px solid var(--color-border);
}

.popover-hint {
  color: var(--color-text-tertiary);
}

.status-scroll {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  max-height: min(60vh, 420px);
  padding-right: var(--space-1);
  overflow-y: auto;
  user-select: text;
}

.status-node-card {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  padding: var(--space-2) var(--space-3);
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
}

.status-node-card.has-failure {
  background: var(--color-danger-soft);
  border-color: var(--color-danger-border);
}

.status-node-head {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
}

.status-node-dot {
  flex: none;
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--color-success);
}

.status-node-dot.is-error {
  background: var(--color-danger);
}

.status-node-headline {
  color: var(--color-text-heading);
  font-weight: 500;
  word-break: break-word;
}

.failure-detail {
  padding-left: 14px;
  font-family: var(--font-mono);
  font-weight: 500;
  color: var(--color-danger-text);
  word-break: break-word;
}

.muted {
  color: var(--color-text-tertiary);
}

.empty-block {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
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
