<template>
  <AppDrawer
    :title="isEdit ? '编辑域名' : '创建域名'"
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
        label="域名"
        tooltip="支持通配符，如 *.galax.com"
        :rules="[
          { required: true, message: '请输入域名' },
          {
            pattern: /^(\*\.)?(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$/,
            message: '请输入合法的域名格式',
          },
        ]"
      >
        <a-input
          v-model:value="formState.name"
          placeholder="请输入域名，例如: console.galax.com"
          :disabled="isEdit"
        />
      </a-form-item>

      <a-form-item
        name="protocol"
        label="协议类型"
        :rules="[{ required: true, message: '请选择协议' }]"
      >
        <a-select
          v-model:value="formState.protocol"
          placeholder="请选择协议类型"
          @change="handleProtocolChange"
        >
          <a-select-option value="http">HTTP</a-select-option>
          <a-select-option value="https">HTTPS</a-select-option>
        </a-select>
      </a-form-item>

      <template v-if="formState.protocol === 'https'">
        <a-form-item
          name="certIdentifier"
          label="关联证书"
          :rules="[{ validator: validateCertIdentifier }]"
        >
          <a-select v-model:value="formState.certIdentifier" placeholder="请选择要绑定的 SSL 证书">
            <a-select-option
              v-for="cert in certificateOptions"
              :key="cert.value"
              :value="cert.value"
            >
              {{ cert.label }}
            </a-select-option>
          </a-select>
        </a-form-item>

        <a-form-item name="mustHttps">
          <a-checkbox v-model:checked="formState.mustHttps">
            强制 HTTPS 跳转
            <span class="form-hint">开启后，访问 HTTP 将被强制重定向至 HTTPS</span>
          </a-checkbox>
        </a-form-item>
      </template>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import type { DomainConfig } from '../../../types/console';
import { useFormDirty } from '../../../composables/useFormDirty';
import AppDrawer from '../../../components/AppDrawer.vue';

const props = withDefaults(
  defineProps<{
    open: boolean;
    isEdit: boolean;
    record: DomainConfig | null;
    certificateOptions: Array<{ label: string; value: string }>;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: DomainConfig): void;
}>();

const formRef = ref();
const formState = reactive({
  name: '',
  protocol: 'http',
  certIdentifier: undefined as string | undefined,
  mustHttps: false,
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

watch(
  () => [props.open, props.isEdit, props.record] as const,
  ([opened, isEdit, record]) => {
    if (!opened) return;
    if (isEdit && record) {
      formState.name = record.host;
      formState.protocol = record.https_mode === 'off' ? 'http' : 'https';
      formState.certIdentifier = record.certificate_id || undefined;
      formState.mustHttps = record.https_mode === 'force';
    } else {
      formState.name = '';
      formState.protocol = 'http';
      formState.certIdentifier = undefined;
      formState.mustHttps = false;
    }
    resetBaseline();
  },
  { immediate: true }
);

function validateCertIdentifier(_rule: unknown, value?: string): Promise<void> {
  if (formState.protocol === 'https' && props.certificateOptions.length === 0 && !value) {
    return Promise.reject(new Error('证书列表为空，请由管理员先在「证书管理」中配置证书'));
  }
  if (formState.protocol === 'https' && !value) {
    return Promise.reject(new Error('请选择关联证书'));
  }
  return Promise.resolve();
}

function handleProtocolChange(val: string): void {
  if (val === 'https' && props.certificateOptions.length > 0) {
    formState.certIdentifier = props.certificateOptions[0].value;
  } else {
    formState.certIdentifier = undefined;
  }
}

async function handleSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }
  const httpsMode =
    formState.protocol === 'http' ? 'off' : formState.mustHttps ? 'force' : 'on';
  emit('submit', {
    host: formState.name,
    https_mode: httpsMode,
    certificate_id: httpsMode === 'off' ? null : formState.certIdentifier || null,
  });
}
</script>
