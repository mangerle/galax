<template>
  <div>
    <a-form-item label="API Key 规则列表">
      <div v-for="(item, index) in formState.keys" :key="index" style="display: flex; gap: 8px; margin-bottom: 8px">
        <a-input v-model:value="item.key" placeholder="API Key 密钥 (例如 sk-live-9876543210)" @change="syncFormToYaml" />
        <a-input v-model:value="item.client_id" placeholder="Client ID (例如 partner-app-01)" @change="syncFormToYaml" />
        <a-button danger type="text" @click="removeKey(index)">删除</a-button>
      </div>
      <a-button type="dashed" block @click="addKey">+ 添加 API Key 项</a-button>
    </a-form-item>

    <a-form-item label="Header 提取键列表">
      <a-select v-model:value="formState.header_names" mode="tags" style="width: 100%" placeholder="默认: X-API-Key, api-key" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="Query 提取参数名列表">
      <a-select v-model:value="formState.query_names" mode="tags" style="width: 100%" placeholder="默认: api_key, apikey" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入下游 Consumer Header">
      <a-input v-model:value="formState.inject_client_header" placeholder="例如 X-Consumer-Id (留空则不注入)" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="剥离请求中的凭证">
      <a-switch v-model:checked="formState.hide_credentials" @change="syncFormToYaml" />
      <span style="margin-left: 8px; color: rgba(0,0,0,0.45)">转发给上游服务前自动从 Header 中剥离 API Key</span>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface KeyItem {
  key: string;
  client_id: string;
}

const formState = reactive({
  keys: [] as KeyItem[],
  header_names: ['X-API-Key', 'api-key'] as string[],
  query_names: ['api_key', 'apikey'] as string[],
  inject_client_header: 'X-Consumer-Id',
  hide_credentials: true,
});

const addKey = () => {
  formState.keys.push({ key: '', client_id: '' });
  syncFormToYaml();
};

const removeKey = (index: number) => {
  formState.keys.splice(index, 1);
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.keys = Array.isArray(obj?.keys) ? obj.keys : [];
    formState.header_names = Array.isArray(obj?.header_names) ? obj.header_names : ['X-API-Key', 'api-key'];
    formState.query_names = Array.isArray(obj?.query_names) ? obj.query_names : ['api_key', 'apikey'];
    formState.inject_client_header = obj?.inject_client_header || '';
    formState.hide_credentials = obj?.hide_credentials !== false;
  } catch (e) {
    // Keep current form state if YAML parsing fails
  }
};

const syncFormToYaml = () => {
  // 过滤掉完全未填写的空行，确保 YAML 清洁
  const activeKeys = formState.keys.filter((k) => k.key.trim() !== '' || k.client_id.trim() !== '');

  const payload: any = {
    keys: activeKeys,
    hide_credentials: formState.hide_credentials,
  };
  if (formState.header_names && formState.header_names.length) {
    payload.header_names = formState.header_names;
  }
  if (formState.query_names && formState.query_names.length) {
    payload.query_names = formState.query_names;
  }
  if (formState.inject_client_header) {
    payload.inject_client_header = formState.inject_client_header;
  }

  emit('update:modelValue', jsYaml.dump(payload));
};

watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      if (formState.keys.length === 0) {
        // 新建时初始化一行空白输入框（包含 placeholder 格式引导，但无预填充值）
        formState.keys.push({ key: '', client_id: '' });
      }
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);
</script>
