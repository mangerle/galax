<template>
  <AppDrawer
    :open="open"
    title="审计日志详情"
    size="md"
    @close="emit('close')"
  >
    <a-descriptions v-if="entry" bordered :column="1" size="small">
      <a-descriptions-item label="日志 ID">
        <span class="mono-text">{{ entry.id }}</span>
      </a-descriptions-item>
      <a-descriptions-item label="操作时间">
        <span class="mono-text">{{ formatDateTimeSeconds(entry.createdAt) }}</span>
      </a-descriptions-item>
      <a-descriptions-item label="操作人">
        <span class="mono-text">{{ entry.username || '-' }}</span>
      </a-descriptions-item>
      <a-descriptions-item label="操作类型">
        <a-space :size="8" wrap>
          <StatusTag :tone="actionMeta.tone">{{ actionMeta.label }}</StatusTag>
          <span class="raw-action mono-text">{{ entry.action }}</span>
        </a-space>
      </a-descriptions-item>
      <a-descriptions-item label="请求方法">
        <StatusTag :tone="auditMethodTone(entry.method)">{{ entry.method }}</StatusTag>
      </a-descriptions-item>
      <a-descriptions-item label="请求路径">
        <div class="path-row">
          <span class="mono-text break-all">{{ entry.path }}</span>
          <CopyButton :text="entry.path" tooltip="复制请求路径" />
        </div>
      </a-descriptions-item>
      <a-descriptions-item label="执行结果">
        <StatusTag :tone="statusMeta.tone">{{ statusMeta.label }}</StatusTag>
      </a-descriptions-item>
      <a-descriptions-item label="详情说明">
        <span v-if="entry.detail" class="break-all">{{ entry.detail }}</span>
        <span v-else class="muted-text">-</span>
      </a-descriptions-item>
    </a-descriptions>

    <template #footer>
      <div class="drawer-footer-right">
        <a-button @click="emit('close')">关闭</a-button>
      </div>
    </template>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import CopyButton from '../../../components/CopyButton.vue';
import StatusTag from '../../../components/StatusTag.vue';
import type { AuditLogEntry } from '../../../types/console';
import { auditMethodTone, auditStatusMeta, formatAuditAction } from '../../../utils/auditLog';
import { formatDateTimeSeconds } from '../../../utils/dateFormat';

const props = defineProps<{
  open: boolean;
  entry: AuditLogEntry | null;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const actionMeta = computed(() =>
  props.entry ? formatAuditAction(props.entry.action) : { label: '-', tone: 'neutral' as const }
);

const statusMeta = computed(() =>
  props.entry ? auditStatusMeta(props.entry.statusCode) : { label: '-', tone: 'neutral' as const }
);
</script>

<style scoped>
.mono-text {
  font-family: var(--font-mono);
  font-size: var(--font-size-sm);
}

.raw-action {
  color: var(--color-text-tertiary);
}

.path-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
}

.break-all {
  word-break: break-all;
}

.muted-text {
  color: var(--color-text-tertiary);
}

.drawer-footer-right {
  display: flex;
  justify-content: flex-end;
  width: 100%;
}
</style>
