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
  gap: 8px;
  padding: 48px 24px;
  border: 1px solid var(--color-border);
  border-radius: 10px;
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
  background: #fff2e8;
  color: var(--color-danger-accent);
  font-size: 22px;
}

.load-failure-title {
  margin-top: 4px;
  font-size: 15px;
  font-weight: 600;
  color: var(--color-text-heading);
}

.load-failure-message {
  max-width: 560px;
  margin-bottom: 8px;
  font-size: 13px;
  line-height: 20px;
  color: var(--color-text-tertiary);
  word-break: break-word;
}
</style>
