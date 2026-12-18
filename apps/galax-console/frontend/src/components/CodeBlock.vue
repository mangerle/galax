<template>
  <div class="code-block">
    <div class="code-block-header">
      <span class="code-block-label">{{ label }}</span>
      <button
        type="button"
        class="code-block-copy"
        :class="{ 'is-copied': copied }"
        aria-live="polite"
        @click="handleCopy"
      >
        <CheckOutlined v-if="copied" />
        <CopyOutlined v-else />
        <span>{{ copied ? '已复制' : copyText }}</span>
      </button>
    </div>
    <pre class="code-block-content"><code>{{ code }}</code></pre>
  </div>
</template>

<script setup lang="ts">
import { CheckOutlined, CopyOutlined } from '@ant-design/icons-vue';
import { useClipboard } from '../composables/useClipboard';

const props = withDefaults(
  defineProps<{
    label: string;
    code: string;
    copyText?: string;
  }>(),
  { copyText: '复制' }
);

const { copy, copied } = useClipboard();

function handleCopy(): void {
  void copy(props.code);
}
</script>

<style scoped>
.code-block {
  overflow: hidden;
  border: 1px solid var(--code-border);
  border-radius: var(--radius-md);
  background: var(--code-bg);
}

.code-block-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-2) var(--space-3);
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
  color: var(--code-muted);
  background: var(--code-bg-header);
  border-bottom: 1px solid var(--code-border);
}

.code-block-label {
  letter-spacing: 0.04em;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.code-block-copy {
  display: inline-flex;
  align-items: center;
  flex: none;
  gap: 4px;
  padding: var(--space-1) var(--space-2);
  font: inherit;
  color: var(--color-primary-hover);
  background: transparent;
  border: 1px solid transparent;
  border-radius: var(--radius-xs);
  cursor: pointer;
  transition: background-color var(--transition-fast), border-color var(--transition-fast),
    color var(--transition-fast);
}

.code-block-copy.is-copied {
  color: var(--code-success);
}

.code-block-copy:hover {
  background: var(--color-primary-soft);
  border-color: var(--color-primary-border);
}

.code-block-copy:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 1px;
}

.code-block-content {
  margin: 0;
  padding: var(--space-4);
  font-family: var(--font-mono);
  font-size: var(--font-size-sm);
  line-height: 1.6;
  color: var(--code-text);
  white-space: pre-wrap;
  word-break: break-all;
}
</style>
