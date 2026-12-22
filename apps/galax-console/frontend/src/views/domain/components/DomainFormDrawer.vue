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

        <a-divider orientation="left">下游 mTLS 双向认证</a-divider>

        <a-form-item
          name="clientAuthMode"
          label="客户端证书校验模式"
          tooltip="按 SNI 域名粒度启用双向 TLS 认证；启用后需提供客户端 CA 根证书"
        >
          <a-select v-model:value="formState.clientAuthMode">
            <a-select-option value="none">关闭（不校验客户端证书）</a-select-option>
            <a-select-option value="optional">可选校验（携带时必须通过验签）</a-select-option>
            <a-select-option value="required">强制校验（必须提供合法客户端证书）</a-select-option>
          </a-select>
        </a-form-item>

        <template v-if="formState.clientAuthMode !== 'none'">
          <a-form-item
            name="clientCaCert"
            label="客户端 CA 证书（PEM 内容或文件路径）"
            :rules="[{ validator: validateClientCaCert }]"
          >
            <a-textarea
              v-model:value="formState.clientCaCert"
              :rows="4"
              class="mono-textarea"
              placeholder="输入文件路径（如 /etc/ssl/client-ca.pem）或粘贴 PEM 证书链（-----BEGIN CERTIFICATE-----）"
            />
          </a-form-item>

          <a-row :gutter="16">
            <a-col :xs="24" :sm="12">
              <a-form-item
                name="clientVerifyDepth"
                label="证书链最大校验深度"
                tooltip="可选，范围 1..16，留空使用 OpenSSL 默认值"
              >
                <a-input-number
                  v-model:value="formState.clientVerifyDepth"
                  class="field-full"
                  :min="1"
                  :max="16"
                  placeholder="默认"
                />
              </a-form-item>
            </a-col>
            <a-col :xs="24" :sm="12">
              <a-form-item
                name="clientForwardHeaders"
                label="透传 X-SSL-Client-* 身份头"
                tooltip="开启后先剥离客户端伪造的同名头，再向后端注入已验签证书信息"
              >
                <a-switch v-model:checked="formState.clientForwardHeaders" />
              </a-form-item>
            </a-col>
          </a-row>
        </template>
      </template>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import type { ClientAuthMode, DomainConfig } from '../../../types/console';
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
  clientAuthMode: 'none' as ClientAuthMode,
  clientCaCert: '',
  clientVerifyDepth: null as number | null,
  clientForwardHeaders: true,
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
      const clientAuth = record.client_auth;
      formState.clientAuthMode = clientAuth?.mode ?? 'none';
      formState.clientCaCert = clientAuth?.ca_cert ?? '';
      formState.clientVerifyDepth = clientAuth?.verify_depth ?? null;
      formState.clientForwardHeaders = clientAuth?.forward_headers ?? true;
    } else {
      formState.name = '';
      formState.protocol = 'http';
      formState.certIdentifier = undefined;
      formState.mustHttps = false;
      formState.clientAuthMode = 'none';
      formState.clientCaCert = '';
      formState.clientVerifyDepth = null;
      formState.clientForwardHeaders = true;
    }
    resetBaseline();
  },
  { immediate: true }
);

function validateClientCaCert(_rule: unknown, value?: string): Promise<void> {
  if (
    formState.protocol === 'https' &&
    formState.clientAuthMode !== 'none' &&
    !(value || '').trim()
  ) {
    return Promise.reject(new Error('启用 mTLS 客户端认证时必须填写客户端 CA 证书路径或 PEM 内容'));
  }
  return Promise.resolve();
}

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
  const clientAuth =
    httpsMode !== 'off' && formState.clientAuthMode !== 'none'
      ? {
          mode: formState.clientAuthMode,
          ca_cert: formState.clientCaCert.trim(),
          verify_depth: formState.clientVerifyDepth ?? undefined,
          forward_headers: formState.clientForwardHeaders,
        }
      : null;
  emit('submit', {
    host: formState.name,
    https_mode: httpsMode,
    certificate_id: httpsMode === 'off' ? null : formState.certIdentifier || null,
    client_auth: clientAuth,
  });
}
</script>

<style scoped>
.mono-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}
</style>
