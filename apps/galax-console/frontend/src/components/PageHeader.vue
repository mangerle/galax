<template>
  <div class="page-header">
    <div class="page-header-main">
      <a-button
        v-if="back"
        type="text"
        class="page-header-back"
        aria-label="返回"
        @click="emit('back')"
      >
        <template #icon><ArrowLeftOutlined /></template>
      </a-button>
      <div class="page-header-titles">
        <h2 class="page-header-title">{{ title }}</h2>
        <p v-if="description || $slots.description" class="page-header-description">
          <slot name="description">{{ description }}</slot>
        </p>
      </div>
    </div>
    <div v-if="$slots.extra" class="page-header-extra">
      <slot name="extra" />
    </div>
  </div>
</template>

<script setup lang="ts">
import { ArrowLeftOutlined } from '@ant-design/icons-vue';

withDefaults(
  defineProps<{
    title: string;
    description?: string;
    /** 是否展示返回按钮（详情页使用） */
    back?: boolean;
  }>(),
  { back: false }
);

const emit = defineEmits<{
  (e: 'back'): void;
}>();
</script>

<style scoped>
.page-header {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--space-4);
  flex-wrap: wrap;
  margin-bottom: var(--space-4);
}

.page-header-main {
  display: flex;
  align-items: flex-start;
  gap: var(--space-1);
  min-width: 0;
}

.page-header-back {
  margin: -4px 0 0 -8px;
  color: var(--color-text-secondary);
}

.page-header-titles {
  min-width: 0;
}

.page-header-title {
  margin: 0;
  font-size: var(--font-size-2xl);
  line-height: 28px;
  font-weight: 600;
  letter-spacing: -0.015em;
  color: var(--color-text-heading);
  overflow-wrap: anywhere;
}

.page-header-description {
  margin: var(--space-1) 0 0;
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
}

.page-header-extra {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}
</style>
