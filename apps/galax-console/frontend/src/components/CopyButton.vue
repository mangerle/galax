<template>
  <a-tooltip :title="resolvedTooltip" :disabled="!iconOnly">
    <a-button
      :type="iconOnly ? 'text' : 'link'"
      size="small"
      class="copy-button"
      :class="{ 'is-copied': copied, 'is-icon-only': iconOnly }"
      :disabled="disabled"
      :aria-label="iconOnly ? (copied ? '已复制' : resolvedTooltip) : undefined"
      aria-live="polite"
      @click="handleCopy"
    >
      <CheckOutlined v-if="copied" />
      <CopyOutlined v-else />
      <span v-if="!iconOnly">{{ copied ? '已复制' : label }}</span>
    </a-button>
  </a-tooltip>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { CheckOutlined, CopyOutlined } from '@ant-design/icons-vue';
import { useClipboard } from '../composables/useClipboard';

const props = withDefaults(
  defineProps<{
    text: string;
    label?: string;
    tooltip?: string;
    iconOnly?: boolean;
    disabled?: boolean;
  }>(),
  {
    label: '复制',
    tooltip: '',
    iconOnly: false,
    disabled: false,
  }
);

const { copy, copied } = useClipboard();

const resolvedTooltip = computed(() => props.tooltip || (props.iconOnly ? props.label : ''));

function handleCopy(): void {
  void copy(props.text);
}
</script>

<style scoped>
.copy-button {
  height: auto;
  padding: 0;
}

.copy-button.is-icon-only {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex: none;
  width: 24px;
  height: 24px;
  padding: 0;
}

.copy-button.is-copied {
  color: var(--color-success-text);
}

.copy-button.is-copied:hover {
  color: var(--color-success-text);
}
</style>
