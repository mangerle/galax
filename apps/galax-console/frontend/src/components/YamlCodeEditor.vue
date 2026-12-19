<template>
  <div class="yaml-editor" :class="{ 'has-error': Boolean(errorMessage) }">
    <div class="editor-toolbar">
      <div class="toolbar-status">
        <span class="status-dot" :class="{ 'is-error': Boolean(errorMessage) }"></span>
        <span class="status-text">
          {{ errorMessage ? (errorLine ? `第 ${errorLine} 行语法错误` : 'YAML 语法错误') : `YAML · ${lineCount} 行` }}
        </span>
      </div>
      <div class="toolbar-actions">
        <a-button
          type="text"
          size="small"
          class="toolbar-btn"
          :disabled="Boolean(errorMessage) || !modelValue.trim()"
          @click="handleFormat"
        >
          格式化
        </a-button>
        <CopyButton :text="modelValue" label="复制" />
      </div>
    </div>

    <div class="editor-body">
      <div ref="gutterRef" class="editor-gutter" aria-hidden="true">
        <div
          v-for="num in lineCount"
          :key="num"
          class="gutter-line"
          :class="{ 'is-error-line': errorLine === num }"
        >
          {{ num }}
        </div>
      </div>

      <div class="editor-stage">
        <pre ref="highlightRef" class="editor-highlight" aria-hidden="true"><code
          v-for="(html, idx) in highlightedLines"
          :key="idx"
          class="code-line"
          :class="{ 'is-error-line': errorLine === idx + 1 }"
          v-html="html"
        ></code></pre>

        <textarea
          ref="textareaRef"
          :value="modelValue"
          class="editor-textarea"
          :placeholder="placeholder"
          :rows="rows"
          spellcheck="false"
          autocomplete="off"
          autocapitalize="off"
          aria-label="YAML 配置编辑器"
          @input="handleInput"
          @scroll="syncScroll"
          @keydown.tab.prevent="handleTab"
          @blur="emit('blur')"
        ></textarea>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue';
import * as jsYaml from 'js-yaml';
import { message } from 'ant-design-vue';
import { highlightYamlLines } from '../utils/yamlHighlight';
import CopyButton from './CopyButton.vue';

const props = withDefaults(
  defineProps<{
    modelValue: string;
    placeholder?: string;
    rows?: number;
    errorMessage?: string;
    errorLine?: number | null;
  }>(),
  {
    placeholder: '# 请输入 YAML 配置',
    rows: 14,
    errorMessage: '',
    errorLine: null,
  }
);

const emit = defineEmits<{
  (e: 'update:modelValue', value: string): void;
  (e: 'blur'): void;
}>();

const gutterRef = ref<HTMLElement | null>(null);
const highlightRef = ref<HTMLElement | null>(null);
const textareaRef = ref<HTMLTextAreaElement | null>(null);

const highlightedLines = computed(() => highlightYamlLines(props.modelValue));
const lineCount = computed(() => Math.max(highlightedLines.value.length, 1));

function handleInput(event: Event): void {
  const target = event.target as HTMLTextAreaElement;
  emit('update:modelValue', target.value);
}

function syncScroll(): void {
  const textarea = textareaRef.value;
  if (!textarea) return;
  if (gutterRef.value) {
    gutterRef.value.scrollTop = textarea.scrollTop;
  }
  if (highlightRef.value) {
    highlightRef.value.scrollTop = textarea.scrollTop;
    highlightRef.value.scrollLeft = textarea.scrollLeft;
  }
}

/** 支持 Tab 键插入 2 个空格缩进，避免在代码编辑器中误触发焦点跳转。 */
function handleTab(): void {
  const textarea = textareaRef.value;
  if (!textarea) return;
  const start = textarea.selectionStart;
  const end = textarea.selectionEnd;
  const value = props.modelValue;
  const next = `${value.slice(0, start)}  ${value.slice(end)}`;
  emit('update:modelValue', next);
  requestAnimationFrame(() => {
    textarea.selectionStart = start + 2;
    textarea.selectionEnd = start + 2;
  });
}

function handleFormat(): void {
  const raw = props.modelValue.trim();
  if (!raw) return;
  try {
    const parsed = jsYaml.load(raw);
    const formatted = jsYaml.dump(parsed, { indent: 2, lineWidth: 100 });
    emit('update:modelValue', formatted);
    message.success('YAML 已格式化');
  } catch {
    message.warning('当前 YAML 存在语法错误，请先修复后再格式化');
  }
}
</script>

<style scoped>
.yaml-editor {
  display: flex;
  flex-direction: column;
  overflow: hidden;
  border: 1px solid var(--code-border);
  border-radius: var(--radius-lg);
  background: var(--code-bg);
}

.yaml-editor.has-error {
  border-color: var(--color-danger);
}

.editor-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  padding: 6px var(--space-3);
  background: var(--code-bg-header);
  border-bottom: 1px solid var(--code-border);
}

.toolbar-status {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: var(--font-size-xs);
  color: var(--code-muted);
  font-variant-numeric: tabular-nums;
}

.status-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--code-success);
}

.status-dot.is-error {
  background: var(--color-danger);
}

.toolbar-actions {
  display: inline-flex;
  align-items: center;
  gap: var(--space-1);
}

.toolbar-btn {
  height: 24px;
  padding: 0 8px;
  font-size: var(--font-size-xs);
  color: var(--code-muted);
}

.toolbar-btn:hover:not(:disabled) {
  color: var(--code-text);
  background: rgba(255, 255, 255, 0.08);
}

.editor-body {
  display: flex;
  position: relative;
  height: 320px;
  font-family: var(--font-mono);
  font-size: 13px;
  line-height: 21px;
}

.editor-gutter {
  flex: none;
  width: 42px;
  padding: 12px 0;
  overflow: hidden;
  text-align: right;
  user-select: none;
  color: var(--code-muted);
  background: var(--code-bg-header);
  border-right: 1px solid var(--code-border);
  font-variant-numeric: tabular-nums;
}

.gutter-line {
  height: 21px;
  padding: 0 10px 0 4px;
  font-size: 12px;
}

.gutter-line.is-error-line {
  color: #fca5a5;
  background: rgba(239, 68, 68, 0.24);
  font-weight: 600;
}

.editor-stage {
  position: relative;
  flex: 1;
  min-width: 0;
  overflow: hidden;
}

.editor-highlight,
.editor-textarea {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  margin: 0;
  padding: 12px 14px;
  font-family: inherit;
  font-size: inherit;
  line-height: inherit;
  tab-size: 2;
  white-space: pre;
  overflow: auto;
  border: none;
  outline: none;
}

.editor-highlight {
  pointer-events: none;
  color: var(--code-text);
  background: transparent;
}

.code-line {
  display: block;
  min-height: 21px;
}

.code-line.is-error-line {
  background: rgba(239, 68, 68, 0.2);
}

.editor-textarea {
  color: transparent;
  caret-color: #f8fafc;
  background: transparent;
  resize: none;
}

.editor-textarea::placeholder {
  color: var(--code-muted);
  opacity: 0.65;
}

.editor-highlight :deep(.yaml-key) {
  color: #7dd3fc;
}

.editor-highlight :deep(.yaml-punct) {
  color: #94a3b8;
}

.editor-highlight :deep(.yaml-string) {
  color: #86efac;
}

.editor-highlight :deep(.yaml-number) {
  color: #fcd34d;
}

.editor-highlight :deep(.yaml-bool) {
  color: #c4b5fd;
}

.editor-highlight :deep(.yaml-comment) {
  color: #64748b;
  font-style: italic;
}

.editor-highlight :deep(.yaml-value) {
  color: var(--code-text);
}
</style>
