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
          placeholder="请输入证书名称，如 console-ssl-cert"
          :disabled="isEdit"
        />
      </a-form-item>

      <a-alert
        v-if="isEdit"
        type="info"
        show-icon
        class="cert-note"
        message="出于信息安全考虑，不回显已保存的私钥内容；如需重新关联，请重新填写证书和私钥。"
      />

      <a-form-item
        name="cert"
        label="证书内容 (Public Key / Certificate PEM)"
        :rules="[{ required: true, message: '请输入公钥证书内容' }]"
      >
        <a-textarea
          v-model:value="formState.cert"
          class="pem-textarea"
          :rows="6"
          placeholder="-----BEGIN CERTIFICATE-----&#10;请输入您的 PEM 编码证书公钥内容...&#10;-----END CERTIFICATE-----"
        />
      </a-form-item>

      <a-form-item
        name="key"
        label="私钥内容 (Private Key PEM)"
        :rules="[{ validator: validateKey }]"
      >
        <a-textarea
          v-model:value="formState.key"
          class="pem-textarea"
          :rows="6"
          placeholder="-----BEGIN PRIVATE KEY-----&#10;请输入您的 PEM 编码证书私钥内容...&#10;-----END PRIVATE KEY-----"
        />
      </a-form-item>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import type { CertificateSummary } from '../../../types/console';
import { useFormDirty } from '../../../composables/useFormDirty';
import AppDrawer from '../../../components/AppDrawer.vue';

export interface CertificateFormPayload {
  id: string;
  cert: string;
  key: string;
}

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
const formState = reactive({
  name: '',
  cert: '',
  key: '',
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

watch(
  () => [props.open, props.isEdit, props.record] as const,
  ([opened, isEdit, record]) => {
    if (!opened) return;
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

function validateKey(_rule: unknown, value?: string): Promise<void> {
  if (props.isEdit && !value) {
    return Promise.resolve();
  }
  if (!value) {
    return Promise.reject(new Error('请输入证书私钥内容'));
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
    id: formState.name,
    cert: formState.cert,
    key: formState.key,
  });
}
</script>

<style scoped>
.cert-note {
  margin-bottom: var(--space-4);
}

.pem-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}
</style>
