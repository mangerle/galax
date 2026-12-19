<template>
  <AppDrawer
    :title="isEdit ? '编辑证书' : '创建证书'"
    size="md"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    :submit-text="isEdit ? '保存' : '创建'"
    @close="emit('close')"
    @submit="handleSubmit"
  >
    <input
      ref="fileInputRef"
      type="file"
      class="sr-only"
      accept=".pem,.crt,.cer,.key,.txt"
      multiple
      @change="handleFileInputChange"
    />

    <!-- 快捷文件拖拽导入区：支持同时拖入 .crt + .key 或合并 .pem 自动分拣 -->
    <div
      class="quick-import-zone"
      :class="{ 'is-dragging': activeDropTarget === 'any' }"
      role="button"
      tabindex="0"
      aria-label="点击或拖拽 PEM 证书与私钥文件导入"
      @click="openFilePicker('any')"
      @keydown.enter.prevent="openFilePicker('any')"
      @keydown.space.prevent="openFilePicker('any')"
      @dragover.prevent="activeDropTarget = 'any'"
      @dragleave.self="activeDropTarget = null"
      @drop.prevent="handleDrop($event, 'any')"
    >
      <UploadOutlined class="import-icon" aria-hidden="true" />
      <div class="import-copy">
        <span class="import-title">点击选择或拖拽 .pem / .crt / .key 文件导入</span>
        <span class="import-hint">
          支持同时拖入证书与私钥文件，或单个合并 PEM 文件，系统会自动识别并分拣填入下方
        </span>
      </div>
    </div>

    <a-form ref="formRef" :model="formState" layout="vertical" scroll-to-first-error>
      <a-form-item
        name="name"
        label="证书名称"
        tooltip="由小写英文、数字、中划线和点号组成，且必须以小写英文或数字开头和结尾"
        :rules="[
          { required: true, message: '请输入证书名称' },
          {
            pattern: /^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/,
            message: '仅支持小写英文、数字、中划线和点号，且不能以中划线或点号开头/结尾',
          },
        ]"
      >
        <a-input
          v-model:value="formState.name"
          placeholder="例如: console-ssl-cert（导入文件时可自动生成）"
          :disabled="isEdit"
        />
      </a-form-item>

      <a-alert
        v-if="isEdit"
        type="info"
        show-icon
        class="cert-note"
        message="出于信息安全考虑，不回显已保存的私钥内容；如需沿用原私钥请保持私钥栏留空。"
      />

      <a-form-item name="cert" required :rules="[{ validator: validateCert }]">
        <template #label>
          <div class="field-label-bar">
            <span>证书内容 (Certificate PEM)</span>
            <a-button
              type="link"
              size="small"
              class="inline-import-btn"
              @click="openFilePicker('cert')"
            >
              <template #icon><UploadOutlined /></template>
              从文件导入
            </a-button>
          </div>
        </template>

        <div
          class="pem-dropzone"
          :class="{
            'is-dragging': activeDropTarget === 'cert',
            'has-error': certCheck.status === 'error',
          }"
          @dragover.prevent="activeDropTarget = 'cert'"
          @dragleave.self="activeDropTarget = null"
          @drop.prevent="handleDrop($event, 'cert')"
        >
          <a-textarea
            v-model:value="formState.cert"
            class="pem-textarea"
            :rows="6"
            spellcheck="false"
            placeholder="-----BEGIN CERTIFICATE-----&#10;粘贴 PEM 编码证书公钥，或将 .crt / .pem 文件拖入此处...&#10;-----END CERTIFICATE-----"
          />
          <div v-if="activeDropTarget === 'cert'" class="drop-overlay">松开鼠标导入证书文件</div>
        </div>

        <div v-if="certCheck.message" class="pem-status" :class="`is-${certCheck.status}`">
          <span class="pem-status-dot" aria-hidden="true"></span>
          <span>{{ certCheck.message }}</span>
        </div>
      </a-form-item>

      <a-form-item name="key" :required="!isEdit" :rules="[{ validator: validateKey }]">
        <template #label>
          <div class="field-label-bar">
            <span>私钥内容 (Private Key PEM)</span>
            <a-button
              type="link"
              size="small"
              class="inline-import-btn"
              @click="openFilePicker('key')"
            >
              <template #icon><UploadOutlined /></template>
              从文件导入
            </a-button>
          </div>
        </template>

        <div
          class="pem-dropzone"
          :class="{
            'is-dragging': activeDropTarget === 'key',
            'has-error': keyCheck.status === 'error',
          }"
          @dragover.prevent="activeDropTarget = 'key'"
          @dragleave.self="activeDropTarget = null"
          @drop.prevent="handleDrop($event, 'key')"
        >
          <a-textarea
            v-model:value="formState.key"
            class="pem-textarea"
            :rows="6"
            spellcheck="false"
            :placeholder="keyPlaceholder"
          />
          <div v-if="activeDropTarget === 'key'" class="drop-overlay">松开鼠标导入私钥文件</div>
        </div>

        <div v-if="keyCheck.message" class="pem-status" :class="`is-${keyCheck.status}`">
          <span class="pem-status-dot" aria-hidden="true"></span>
          <span>{{ keyCheck.message }}</span>
        </div>
      </a-form-item>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import { UploadOutlined } from '@ant-design/icons-vue';
import { message } from 'ant-design-vue';
import type { CertificateSummary } from '../../../types/console';
import { useFormDirty } from '../../../composables/useFormDirty';
import {
  MAX_PEM_FILE_BYTES,
  deriveCertNameFromFilename,
  inspectCertificatePem,
  inspectPrivateKeyPem,
  isLikelyBinaryContent,
  splitCombinedPem,
} from '../../../utils/pemInspector';
import AppDrawer from '../../../components/AppDrawer.vue';

export interface CertificateFormPayload {
  id: string;
  cert: string;
  key: string;
}

type ImportTarget = 'any' | 'cert' | 'key';

const props = withDefaults(
  defineProps<{
    open: boolean;
    isEdit: boolean;
    record: CertificateSummary | null;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: CertificateFormPayload): void;
}>();

const formRef = ref();
const fileInputRef = ref<HTMLInputElement | null>(null);
const pendingImportTarget = ref<ImportTarget>('any');
const activeDropTarget = ref<ImportTarget | null>(null);

const formState = reactive({
  name: '',
  cert: '',
  key: '',
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

const certCheck = computed(() => inspectCertificatePem(formState.cert));
const keyCheck = computed(() => inspectPrivateKeyPem(formState.key, props.isEdit));
const keyPlaceholder = computed(() =>
  props.isEdit
    ? '留空则沿用已保存的私钥；如需轮换密钥对，可拖入或粘贴新的明文私钥 PEM...'
    : '-----BEGIN PRIVATE KEY-----\n粘贴未加密的 PEM 私钥，或将 .key / .pem 文件拖入此处...\n-----END PRIVATE KEY-----'
);

watch(
  () => [props.open, props.isEdit, props.record] as const,
  ([opened, isEdit, record]) => {
    if (!opened) return;
    activeDropTarget.value = null;
    if (isEdit && record) {
      formState.name = record.id;
      // 编辑时 key 保持为空：列表接口不回显私钥，空 key 提交由后端保留原值。
      formState.cert = record.cert || '';
      formState.key = '';
    } else {
      formState.name = '';
      formState.cert = '';
      formState.key = '';
    }
    resetBaseline();
  },
  { immediate: true }
);

function openFilePicker(target: ImportTarget): void {
  pendingImportTarget.value = target;
  const input = fileInputRef.value;
  if (!input) return;
  input.value = '';
  input.click();
}

async function importPemFiles(files: FileList | File[], target: ImportTarget): Promise<void> {
  const list = Array.from(files);
  if (list.length === 0) return;

  let importedCert = false;
  let importedKey = false;
  let suggestedName = '';

  for (const file of list) {
    if (file.size > MAX_PEM_FILE_BYTES) {
      message.warning(`文件 ${file.name} 超过 256KB 限制，请确认是否为标准 PEM 文本文件`);
      continue;
    }
    let content: string;
    try {
      content = await file.text();
    } catch {
      message.error(`读取文件 ${file.name} 失败`);
      continue;
    }
    if (isLikelyBinaryContent(content)) {
      message.error(`文件 ${file.name} 为二进制格式（如 .pfx / .der），请先转换为 PEM 文本格式`);
      continue;
    }

    const trimmed = content.trim();
    if (!trimmed) {
      message.warning(`文件 ${file.name} 内容为空`);
      continue;
    }

    if (!suggestedName) {
      suggestedName = deriveCertNameFromFilename(file.name);
    }

    const { certPem, keyPem } = splitCombinedPem(trimmed);
    if (certPem || keyPem) {
      if (certPem) {
        formState.cert = certPem;
        importedCert = true;
      }
      if (keyPem) {
        formState.key = keyPem;
        importedKey = true;
      }
    } else if (target === 'cert') {
      formState.cert = trimmed;
      importedCert = true;
    } else if (target === 'key') {
      formState.key = trimmed;
      importedKey = true;
    } else {
      message.warning(`文件 ${file.name} 未识别到标准 PEM 块，请确认文件内容`);
    }
  }

  // 新建模式且未填名称时，自动根据文件名推导合法默认名称
  if (!props.isEdit && !formState.name.trim() && suggestedName) {
    formState.name = suggestedName;
  }

  if (importedCert && importedKey) {
    message.success('已自动识别并填入证书与私钥');
  } else if (importedCert) {
    message.success('已导入证书内容');
  } else if (importedKey) {
    message.success('已导入私钥内容');
  }
}

async function handleFileInputChange(event: Event): Promise<void> {
  const input = event.target as HTMLInputElement;
  if (input.files && input.files.length > 0) {
    await importPemFiles(input.files, pendingImportTarget.value);
  }
}

async function handleDrop(event: DragEvent, target: ImportTarget): Promise<void> {
  activeDropTarget.value = null;
  const files = event.dataTransfer?.files;
  if (files && files.length > 0) {
    await importPemFiles(files, target);
  }
}

function validateCert(_rule: unknown, value?: string): Promise<void> {
  if (!value || !value.trim()) {
    return Promise.reject(new Error('请输入或导入公钥证书内容'));
  }
  const result = inspectCertificatePem(value);
  if (result.status === 'error') {
    return Promise.reject(new Error(result.message));
  }
  return Promise.resolve();
}

function validateKey(_rule: unknown, value?: string): Promise<void> {
  if (props.isEdit && (!value || !value.trim())) {
    return Promise.resolve();
  }
  if (!value || !value.trim()) {
    return Promise.reject(new Error('请输入或导入证书私钥内容'));
  }
  const result = inspectPrivateKeyPem(value, props.isEdit);
  if (result.status === 'error') {
    return Promise.reject(new Error(result.message));
  }
  return Promise.resolve();
}

async function handleSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }
  emit('submit', {
    id: formState.name.trim(),
    cert: formState.cert.trim(),
    key: formState.key.trim(),
  });
}
</script>

<style scoped>
.quick-import-zone {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-4);
  margin-bottom: var(--space-5);
  cursor: pointer;
  background: var(--color-bg-subtle);
  border: 1px dashed var(--color-border-strong);
  border-radius: var(--radius-lg);
  transition: border-color var(--transition-fast), background-color var(--transition-fast);
}

.quick-import-zone:hover,
.quick-import-zone.is-dragging {
  border-color: var(--color-primary);
  background: var(--color-primary-soft);
}

.quick-import-zone:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.import-icon {
  flex: none;
  font-size: 20px;
  color: var(--color-primary);
}

.import-copy {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}

.import-title {
  font-size: var(--font-size-sm);
  font-weight: 500;
  color: var(--color-text-heading);
}

.import-hint {
  font-size: var(--font-size-xs);
  line-height: 1.5;
  color: var(--color-text-tertiary);
}

.cert-note {
  margin-bottom: var(--space-4);
}

.field-label-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  width: 100%;
}

:deep(.ant-form-item-label > label) {
  width: 100%;
}

.inline-import-btn {
  height: auto;
  padding: 0;
  font-size: var(--font-size-xs);
}

.pem-dropzone {
  position: relative;
  border-radius: var(--radius-md);
}

.pem-dropzone.is-dragging :deep(.ant-input) {
  border-color: var(--color-primary);
  box-shadow: 0 0 0 2px var(--color-primary-soft);
}

.pem-dropzone.has-error :deep(.ant-input) {
  border-color: var(--color-danger);
}

.drop-overlay {
  position: absolute;
  inset: 0;
  z-index: 2;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: var(--font-size-sm);
  font-weight: 500;
  color: var(--color-primary);
  pointer-events: none;
  background: var(--color-primary-soft);
  border: 1px dashed var(--color-primary);
  border-radius: var(--radius-md);
  backdrop-filter: blur(2px);
}

.pem-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}

.pem-status {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-top: 6px;
  font-size: var(--font-size-xs);
  line-height: 1.4;
}

.pem-status-dot {
  flex: none;
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: currentColor;
}

.pem-status.is-valid {
  color: var(--color-success-text);
}

.pem-status.is-warning {
  color: var(--color-warning-text);
}

.pem-status.is-error {
  color: var(--color-danger-text);
}

.pem-status.is-empty {
  color: var(--color-text-muted);
}
</style>
