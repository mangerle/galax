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
    class="app-drawer"
    @close="requestClose"
  >
    <template v-if="$slots.extra" #extra>
      <slot name="extra" />
    </template>
    <div class="app-drawer-body">
      <slot />
    </div>
    <template v-if="showFooter" #footer>
      <div class="app-drawer-footer">
        <slot name="footer">
          <span class="shortcut-hint" aria-hidden="true">
            <kbd>Ctrl</kbd> / <kbd>Cmd</kbd> + <kbd>Enter</kbd> 提交
          </span>
          <a-space>
            <a-button :disabled="submitting" @click="requestClose">{{ cancelText }}</a-button>
            <a-button
              type="primary"
              :loading="submitting"
              :disabled="submitDisabled"
              title="快捷键：Ctrl / Cmd + Enter"
              @click="emit('submit')"
            >
              {{ submitText }}
            </a-button>
          </a-space>
        </slot>
      </div>
    </template>
  </a-drawer>
</template>

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, useSlots, watch } from 'vue';
import { Modal } from 'ant-design-vue';
import {
  allocateDrawerId,
  isTopDrawer,
  pushDrawerToStack,
  removeDrawerFromStack,
} from '../utils/drawerStack';

/** 抽屉宽度档位：sm 用于紧凑表单，md 为标准编辑抽屉，lg 用于复杂规则配置与常规详情，xl 用于含嵌套表格的重型详情。 */
export type DrawerSize = 'sm' | 'md' | 'lg' | 'xl';

const DRAWER_WIDTH_MAP: Record<DrawerSize, number> = {
  sm: 480,
  md: 640,
  lg: 760,
  xl: 880,
};

const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    size?: DrawerSize;
    /** 可选像素宽度覆盖，默认使用 size 档位 */
    width?: number;
    destroyOnClose?: boolean;
    dirty?: boolean;
    submitting?: boolean;
    /** 传入后自动渲染统一底部操作栏（取消 + 主操作按钮） */
    submitText?: string;
    submitDisabled?: boolean;
    cancelText?: string;
  }>(),
  {
    size: 'md',
    destroyOnClose: true,
    dirty: false,
    submitting: false,
    submitDisabled: false,
    cancelText: '取消',
  }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit'): void;
}>();

const slots = useSlots();
const drawerId = allocateDrawerId();

watch(
  () => props.open,
  (opened) => {
    if (opened) {
      pushDrawerToStack(drawerId);
    } else {
      removeDrawerFromStack(drawerId);
    }
  },
  { immediate: true }
);

// 使用 CSS min() 约束抽屉最大宽度，窄屏下贴合视口避免内容被裁剪
const responsiveWidth = computed(() => {
  const resolved = props.width ?? DRAWER_WIDTH_MAP[props.size];
  return `min(${resolved}px, 100vw)`;
});

const showFooter = computed(() => Boolean(props.submitText) || Boolean(slots.footer));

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

function handleGlobalKeydown(event: KeyboardEvent): void {
  if (
    !props.open ||
    !isTopDrawer(drawerId) ||
    props.submitting ||
    props.submitDisabled ||
    !props.submitText
  ) {
    return;
  }
  if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
    event.preventDefault();
    emit('submit');
  }
}

onMounted(() => {
  window.addEventListener('keydown', handleGlobalKeydown);
});

onBeforeUnmount(() => {
  removeDrawerFromStack(drawerId);
  window.removeEventListener('keydown', handleGlobalKeydown);
});

defineExpose({ requestClose });
</script>

<style scoped>
.app-drawer-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  width: 100%;
}

.shortcut-hint {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
  white-space: nowrap;
}

.shortcut-hint kbd {
  padding: 1px 5px;
  font-family: var(--font-mono);
  font-size: 11px;
  line-height: 16px;
  color: var(--color-text-secondary);
  background: var(--color-bg-muted);
  border: 1px solid var(--color-border-strong);
  border-radius: var(--radius-xs);
}

.app-drawer :deep(.ant-drawer-wrapper-body) {
  display: flex;
  flex-direction: column;
}

.app-drawer :deep(.ant-drawer-body) {
  flex: 1;
  padding: var(--space-5);
  overflow-y: auto;
}

.app-drawer :deep(.ant-drawer-footer) {
  flex: none;
  padding: var(--space-3) var(--space-5);
  border-top: 1px solid var(--color-border);
  background: var(--color-bg-container);
}

@media (max-width: 560px) {
  .shortcut-hint {
    display: none;
  }
}

@media (max-width: 768px) {
  .app-drawer :deep(.ant-drawer-body) {
    padding: var(--space-4);
  }

  .app-drawer :deep(.ant-drawer-footer) {
    padding: var(--space-3) var(--space-4);
  }
}
</style>
