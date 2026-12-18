<template>
  <section class="form-section">
    <button
      type="button"
      class="form-section-header"
      :aria-expanded="open"
      @click="toggle"
    >
      <span class="form-section-heading">
        <span class="form-section-title">{{ title }}</span>
        <span v-if="description" class="form-section-description">{{ description }}</span>
      </span>
      <DownOutlined class="form-section-chevron" :class="{ 'is-collapsed': !open }" />
    </button>
    <div v-show="open" class="form-section-body">
      <slot />
    </div>
  </section>
</template>

<script setup lang="ts">
import { ref } from 'vue';
import { DownOutlined } from '@ant-design/icons-vue';

const props = withDefaults(
  defineProps<{
    title: string;
    description?: string;
    defaultOpen?: boolean;
    /** 折叠状态持久化键，用于记住长表单各分区的展开状态 */
    storageKey?: string;
  }>(),
  { description: '', defaultOpen: true, storageKey: '' }
);

function storageName(): string {
  return `galax-console-form-section:${props.storageKey}`;
}

function readInitialOpen(): boolean {
  if (!props.storageKey) {
    return props.defaultOpen;
  }
  try {
    const stored = localStorage.getItem(storageName());
    if (stored === '1') return true;
    if (stored === '0') return false;
  } catch {
    // 存储不可用时回退默认状态
  }
  return props.defaultOpen;
}

const open = ref(readInitialOpen());

function toggle(): void {
  open.value = !open.value;
  if (!props.storageKey) {
    return;
  }
  try {
    localStorage.setItem(storageName(), open.value ? '1' : '0');
  } catch {
    // 存储不可用时仅保留内存状态
  }
}
</script>

<style scoped>
.form-section {
  margin-bottom: var(--space-4);
  border-bottom: 1px solid var(--color-border);
}

.form-section:last-child {
  border-bottom: none;
}

.form-section-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  width: 100%;
  padding: var(--space-2) 0 var(--space-3);
  font: inherit;
  text-align: left;
  cursor: pointer;
  background: transparent;
  border: none;
}

.form-section-header:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
  border-radius: var(--radius-xs);
}

.form-section-heading {
  display: flex;
  align-items: baseline;
  gap: var(--space-2);
  flex-wrap: wrap;
  min-width: 0;
}

.form-section-title {
  font-size: var(--font-size-base);
  font-weight: 600;
  color: var(--color-text-heading);
}

.form-section-description {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.form-section-chevron {
  flex: none;
  font-size: 12px;
  color: var(--color-text-tertiary);
  transition: transform var(--transition-fast);
}

.form-section-chevron.is-collapsed {
  transform: rotate(-90deg);
}

.form-section-body {
  padding-bottom: var(--space-1);
}
</style>
