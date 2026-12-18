<template>
  <span class="status-tag" :class="[`tone-${tone}`, { 'is-truncated': truncate }]">
    <span v-if="dot" class="status-tag-dot" aria-hidden="true"></span>
    <span v-if="truncate" class="status-tag-text"><slot /></span>
    <slot v-else />
  </span>
</template>

<script setup lang="ts">
/** 状态标签语义色调。 */
export type StatusTone =
  | 'success'
  | 'warning'
  | 'danger'
  | 'info'
  | 'primary'
  | 'violet'
  | 'neutral';

withDefaults(
  defineProps<{
    tone?: StatusTone;
    /** 是否展示与文字同色的状态圆点，用于运行状态类标签提升扫描效率 */
    dot?: boolean;
    /** 是否在超出容器宽度时省略并显示 tooltip */
    truncate?: boolean;
  }>(),
  { tone: 'neutral', dot: false, truncate: false }
);
</script>

<style scoped>
.status-tag {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  height: 22px;
  padding: 0 8px;
  font-size: var(--font-size-xs);
  font-weight: 500;
  line-height: 20px;
  max-width: 100%;
  min-width: 0;
  white-space: nowrap;
  border: 1px solid transparent;
  border-radius: var(--radius-pill);
}

.status-tag.is-truncated {
  overflow: hidden;
}

.status-tag-text {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.status-tag-dot {
  flex: none;
  width: 6px;
  height: 6px;
  background: currentColor;
  border-radius: 50%;
}

.tone-success {
  color: var(--color-success-text);
  background: var(--color-success-soft);
  border-color: var(--color-success-border);
}

.tone-warning {
  color: var(--color-warning-text);
  background: var(--color-warning-soft);
  border-color: var(--color-warning-border);
}

.tone-danger {
  color: var(--color-danger-text);
  background: var(--color-danger-soft);
  border-color: var(--color-danger-border);
}

.tone-info {
  color: var(--color-info-text);
  background: var(--color-info-soft);
  border-color: var(--color-info-border);
}

.tone-primary {
  color: var(--color-primary);
  background: var(--color-primary-soft);
  border-color: var(--color-primary-border);
}

.tone-violet {
  color: var(--color-violet-text);
  background: var(--color-violet-soft);
  border-color: var(--color-violet-border);
}

.tone-neutral {
  color: var(--color-text-secondary);
  background: var(--color-bg-muted);
  border-color: var(--color-border-strong);
}
</style>
