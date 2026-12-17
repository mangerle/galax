<template>
  <a-drawer
    :open="open"
    :title="title"
    placement="right"
    :width="responsiveWidth"
    :destroy-on-close="destroyOnClose"
    :closable="!submitting"
    :mask-closable="!submitting"
    :keyboard="!submitting"
    @close="requestClose"
  >
    <template v-if="$slots.extra" #extra>
      <slot name="extra" />
    </template>
    <slot />
    <template v-if="$slots.footer" #footer>
      <slot name="footer" />
    </template>
  </a-drawer>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { Modal } from 'ant-design-vue';

const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    width?: number;
    destroyOnClose?: boolean;
    dirty?: boolean;
    submitting?: boolean;
  }>(),
  {
    width: 640,
    destroyOnClose: true,
    dirty: false,
    submitting: false,
  }
);

const emit = defineEmits<{
  (e: 'close'): void;
}>();

// 使用 CSS min() 约束抽屉最大宽度，窄屏下贴合视口避免内容被裁剪
const responsiveWidth = computed(() => `min(${props.width}px, 100vw)`);

/**
 * 统一关闭入口：提交中拒绝关闭，存在未保存修改时二次确认，确认后再通知父级关闭。
 */
function requestClose(): void {
  if (props.submitting) {
    return;
  }
  if (!props.dirty) {
    emit('close');
    return;
  }
  Modal.confirm({
    title: '放弃未保存的修改？',
    content: '关闭后当前编辑内容将丢失，且无法恢复。',
    okText: '放弃修改',
    cancelText: '继续编辑',
    okButtonProps: { danger: true },
    onOk: () => {
      emit('close');
    },
  });
}

defineExpose({ requestClose });
</script>
