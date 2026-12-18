<template>
  <div class="load-failure" role="alert">
    <div class="load-failure-icon" aria-hidden="true">
      <WarningOutlined />
    </div>
    <div class="load-failure-title">{{ title }}</div>
    <div class="load-failure-message">{{ message }}</div>
    <a-button type="primary" @click="emit('retry')">{{ retryText }}</a-button>
  </div>
</template>

<script setup lang="ts">
import { WarningOutlined } from '@ant-design/icons-vue';

withDefaults(
  defineProps<{
    title?: string;
    message: string;
    retryText?: string;
  }>(),
  {
    title: '加载失败',
    retryText: '重新加载',
  }
);

const emit = defineEmits<{
  (e: 'retry'): void;
}>();
</script>

<style scoped>
.load-failure {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: var(--space-2);
  padding: var(--space-8) var(--space-6);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-lg);
  background: var(--color-bg-subtle);
  text-align: center;
}

.load-failure-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 44px;
  height: 44px;
  border-radius: 50%;
  background: var(--color-danger-soft);
  color: var(--color-danger-accent);
  font-size: 22px;
}

.load-failure-title {
  margin-top: var(--space-1);
  font-size: var(--font-size-lg);
  font-weight: 600;
  color: var(--color-text-heading);
}

.load-failure-message {
  max-width: 560px;
  margin-bottom: var(--space-2);
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
  word-break: break-word;
}
</style>
