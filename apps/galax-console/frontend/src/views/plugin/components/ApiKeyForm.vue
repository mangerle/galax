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
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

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

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['keys', 'header_names', 'query_names', 'inject_client_header', 'hide_credentials'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) {
        if (formState.keys.length === 0) {
          formState.keys.push({ key: '', client_id: '' });
        }
        return;
      }
      formState.keys = Array.isArray(obj.keys) ? (obj.keys as KeyItem[]) : [];
      formState.header_names = Array.isArray(obj.header_names)
        ? (obj.header_names as string[])
        : ['X-API-Key', 'api-key'];
      formState.query_names = Array.isArray(obj.query_names)
        ? (obj.query_names as string[])
        : ['api_key', 'apikey'];
      formState.inject_client_header = typeof obj.inject_client_header === 'string' ? obj.inject_client_header : '';
      formState.hide_credentials = obj.hide_credentials !== false;
    },
    toObject: () => {
      // 过滤掉完全未填写的空行，确保 YAML 清洁
      const activeKeys = formState.keys.filter((k) => k.key.trim() !== '' || k.client_id.trim() !== '');
      const payload: Record<string, unknown> = {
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
      return payload;
    },
  }
);

const addKey = () => {
  formState.keys.push({ key: '', client_id: '' });
  syncFormToYaml();
};

const removeKey = (index: number) => {
  formState.keys.splice(index, 1);
  syncFormToYaml();
};
</script>
