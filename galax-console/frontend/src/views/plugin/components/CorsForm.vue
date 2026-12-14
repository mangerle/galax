<template>
  <div>
    <a-form-item label="允许的 Origin (跨域源)">
      <a-select v-model:value="formState.allow_origins" mode="tags" style="width: 100%" placeholder="输入域名并按回车，例如: https://example.com" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="允许的 HTTP 请求方法">
      <a-select v-model:value="formState.allow_methods" mode="multiple" style="width: 100%" placeholder="请选择或输入允许的 HTTP 方法" @change="syncFormToYaml">
        <a-select-option value="GET">GET</a-select-option>
        <a-select-option value="POST">POST</a-select-option>
        <a-select-option value="PUT">PUT</a-select-option>
        <a-select-option value="DELETE">DELETE</a-select-option>
        <a-select-option value="PATCH">PATCH</a-select-option>
        <a-select-option value="OPTIONS">OPTIONS</a-select-option>
      </a-select>
    </a-form-item>
    <a-form-item label="允许的 HTTP 请求头">
      <a-select v-model:value="formState.allow_headers" mode="tags" style="width: 100%" placeholder="输入 Header 键并按回车" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="允许携带凭证 (Credentials)">
      <div style="display: flex; justify-content: space-between; align-items: center">
        <span>Access-Control-Allow-Credentials 是否设为 true</span>
        <a-switch v-model:checked="formState.allow_credentials" @change="syncFormToYaml" />
      </div>
    </a-form-item>
    <a-form-item label="预检缓存最大时间 (Max Age, 秒)">
      <a-input-number v-model:value="formState.max_age" :min="0" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// Cors 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  allow_origins: [] as string[],
  allow_methods: [] as string[],
  allow_headers: [] as string[],
  allow_credentials: true,
  max_age: 3600,
});

const toStringList = (val: unknown): string[] => {
  if (Array.isArray(val)) return val.map(String);
  if (typeof val === 'string' && val) return [val];
  return [];
};

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'allow_origins',
      'allow_methods',
      'allow_headers',
      'allow_credentials',
      'max_age',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.allow_origins = toStringList(obj.allow_origins);
      formState.allow_methods = toStringList(obj.allow_methods);
      formState.allow_headers = toStringList(obj.allow_headers);
      formState.allow_credentials = obj.allow_credentials !== false;
      formState.max_age = Number(obj.max_age ?? 3600);
    },
    toObject: () => ({
      allow_origins: formState.allow_origins,
      allow_methods: formState.allow_methods,
      allow_headers: formState.allow_headers,
      allow_credentials: formState.allow_credentials,
      max_age: formState.max_age,
    }),
  }
);
</script>
