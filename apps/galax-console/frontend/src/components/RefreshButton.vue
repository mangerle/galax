<template>
  <a-tooltip :title="tooltip">
    <a-button :loading="loading" :aria-label="tooltip" @click="emit('click')">
      <template #icon><RedoOutlined /></template>
    </a-button>
  </a-tooltip>
</template>

<script setup lang="ts">
import { RedoOutlined } from '@ant-design/icons-vue';

withDefaults(
  defineProps<{
    loading?: boolean;
    tooltip?: string;
  }>(),
  {
    loading: false,
    tooltip: '刷新',
  }
);

const emit = defineEmits<{
  (e: 'click'): void;
}>();
</script>
