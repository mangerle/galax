<template>
  <a-drawer
    :open="open"
    :title="title"
    placement="right"
    :width="responsiveWidth"
    :destroy-on-close="destroyOnClose"
    @close="emit('close')"
  >
    <template v-if="$slots.extra" #extra>
      <slot name="extra" />
    </template>
    <slot />
  </a-drawer>
</template>

<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    width?: number;
    destroyOnClose?: boolean;
  }>(),
  {
    width: 640,
    destroyOnClose: false,
  }
);

// 使用 CSS min() 约束抽屉最大宽度，窄屏下贴合视口避免内容被裁剪
const responsiveWidth = computed(() => `min(${props.width}px, 100vw)`);

const emit = defineEmits<{
  (e: 'close'): void;
}>();
</script>
