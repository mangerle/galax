<template>
  <div class="table-empty-state">
    <div class="empty-icon" aria-hidden="true">
      <InboxOutlined />
    </div>
    <div class="empty-title">{{ title }}</div>
    <p v-if="description" class="empty-description">{{ description }}</p>
    <a-button v-if="actionText" type="primary" @click="emit('action')">{{ actionText }}</a-button>
  </div>
</template>

<script setup lang="ts">
import { InboxOutlined } from '@ant-design/icons-vue';

withDefaults(
  defineProps<{
    title: string;
    description?: string;
    actionText?: string;
  }>(),
  { description: '', actionText: '' }
);

const emit = defineEmits<{
  (e: 'action'): void;
}>();
</script>

<style scoped>
.table-empty-state {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: var(--space-2);
  padding: var(--space-6) var(--space-4);
  text-align: center;
}

.empty-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 42px;
  height: 42px;
  font-size: 20px;
  color: var(--color-text-muted);
  background: var(--color-bg-muted);
  border-radius: 50%;
}

.empty-title {
  font-size: var(--font-size-base);
  font-weight: 600;
  color: var(--color-text-heading);
}

.empty-description {
  max-width: 420px;
  margin: 0 0 var(--space-1);
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
}
</style>
