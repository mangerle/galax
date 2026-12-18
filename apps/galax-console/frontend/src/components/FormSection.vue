<template>
  <section class="form-section">
    <button
      type="button"
      class="form-section-header"
      :aria-expanded="open"
      @click="open = !open"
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
  }>(),
  { description: '', defaultOpen: true }
);

const open = ref(props.defaultOpen);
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
