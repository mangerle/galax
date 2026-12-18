<template>
  <div>
    <a-form-item label="允许的时钟偏差 (单位: 秒)">
      <a-input-number v-model:value="formState.clock_skew_seconds" :min="0" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="强制校验请求体摘要 (X-Body-Sha256)" tooltip="开启后 POST/PUT/PATCH/DELETE 等带请求体方法必须携带 X-Body-Sha256 头参与签名完整性保护">
          <a-switch v-model:checked="formState.require_body_sha256" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="请求体摘要缓冲上限 (字节)" tooltip="声明 X-Body-Sha256 时请求体的最大内存缓冲大小（默认 10MiB = 10485760）">
          <a-input-number v-model:value="formState.max_body_buffer_bytes" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <div style="font-weight: bold; margin-bottom: 12px">App Key 与 Secret 映射：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="10">App Key</a-col>
        <a-col :span="11">Secret</a-col>
        <a-col :span="3" style="text-align: center">操作</a-col>
      </a-row>
      <div v-if="formState.app_secrets.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(item, index) in formState.app_secrets" :key="index" class="factor-row" :gutter="8">
        <a-col :span="10">
          <a-input v-model:value="item.key" placeholder="例如: my_app_key" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="11">
          <a-input v-model:value="item.value" placeholder="例如: my_app_secret" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="3" style="text-align: center">
          <a-button type="link" danger @click="removeAppSecretItem(index)" style="padding: 0">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <div style="margin-top: 8px">
      <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="addAppSecretItem"
          >
            <template #icon><PlusOutlined /></template>
            添加秘钥项
          </a-button>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// ApiSignature 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const DEFAULT_MAX_BODY_BUFFER_BYTES = 10 * 1024 * 1024;

const formState = reactive({
  clock_skew_seconds: 300,
  require_body_sha256: true,
  max_body_buffer_bytes: DEFAULT_MAX_BODY_BUFFER_BYTES,
  app_secrets: [] as { key: string; value: string }[],
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'clock_skew_seconds',
      'require_body_sha256',
      'max_body_buffer_bytes',
      'app_secrets',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.clock_skew_seconds = Number(obj.clock_skew_seconds ?? 300);
      formState.require_body_sha256 = obj.require_body_sha256 !== false;
      formState.max_body_buffer_bytes = Number(
        obj.max_body_buffer_bytes ?? DEFAULT_MAX_BODY_BUFFER_BYTES
      );
      const rawSecrets =
        obj.app_secrets && typeof obj.app_secrets === 'object' && !Array.isArray(obj.app_secrets)
          ? (obj.app_secrets as Record<string, unknown>)
          : {};
      formState.app_secrets = Object.entries(rawSecrets).map(([k, v]) => ({
        key: k,
        value: String(v ?? ''),
      }));
    },
    toObject: () => {
      const secretsMap: Record<string, string> = {};
      formState.app_secrets.forEach((item) => {
        if (item.key.trim()) {
          secretsMap[item.key.trim()] = item.value;
        }
      });
      return {
        clock_skew_seconds: formState.clock_skew_seconds,
        require_body_sha256: formState.require_body_sha256,
        max_body_buffer_bytes: formState.max_body_buffer_bytes || DEFAULT_MAX_BODY_BUFFER_BYTES,
        app_secrets: secretsMap,
      };
    },
  }
);

const addAppSecretItem = () => {
  formState.app_secrets.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeAppSecretItem = (index: number) => {
  formState.app_secrets.splice(index, 1);
  syncFormToYaml();
};
</script>

<style scoped>
.factor-table {
  border: 1px solid var(--color-border);
  border-radius: 4px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: var(--color-bg-subtle);
  padding: 8px 12px;
  font-weight: bold;
  border-bottom: 1px solid var(--color-border-strong);
  font-size: 13px;
  color: rgba(0, 0, 0, 0.85);
}

.factor-row {
  padding: 8px 12px;
  border-bottom: 1px solid var(--color-border);
  align-items: center;
}

.factor-row:last-child {
  border-bottom: none;
}

.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: var(--color-bg-container);
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}


</style>
