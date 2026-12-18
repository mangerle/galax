<template>
  <ActionIconButton
    :icon="RedoOutlined"
    :tooltip="tooltip"
    :loading="loading"
    @click="emit('click')"
  />
</template>

<script setup lang="ts">
import { RedoOutlined } from '@ant-design/icons-vue';
import ActionIconButton from './ActionIconButton.vue';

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
