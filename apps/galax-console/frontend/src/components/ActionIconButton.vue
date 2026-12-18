<template>
  <a-tooltip :title="tooltip">
    <span class="icon-action-wrapper">
      <a-button
        class="icon-action-button"
        :type="type"
        :danger="danger"
        :loading="loading"
        :disabled="disabled"
        :aria-label="ariaLabel || tooltip"
        :aria-pressed="ariaPressed"
        @click="emit('click')"
      >
        <template #icon>
          <component :is="icon" />
        </template>
      </a-button>
    </span>
  </a-tooltip>
</template>

<script setup lang="ts">
import type { Component } from 'vue';

withDefaults(
  defineProps<{
    icon: Component;
    tooltip: string;
    ariaLabel?: string;
    type?: 'primary' | 'default' | 'dashed' | 'text' | 'link';
    danger?: boolean;
    loading?: boolean;
    disabled?: boolean;
    ariaPressed?: boolean;
  }>(),
  {
    ariaLabel: '',
    type: 'default',
    danger: false,
    loading: false,
    disabled: false,
    ariaPressed: undefined,
  }
);

const emit = defineEmits<{
  (e: 'click'): void;
}>();
</script>

<style scoped>
.icon-action-wrapper {
  display: inline-flex;
  flex: none;
}

.icon-action-button {
  width: 34px;
  padding: 0;
}
</style>
