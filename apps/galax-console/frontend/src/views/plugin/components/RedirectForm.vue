<template>
  <div>
    <a-form-item label="重定向状态码 (HTTP Status)">
      <a-select v-model:value="formState.status" style="width: 100%" @change="syncFormToYaml">
        <a-select-option :value="301">301 Moved Permanently</a-select-option>
        <a-select-option :value="302">302 Found</a-select-option>
        <a-select-option :value="307">307 Temporary Redirect</a-select-option>
        <a-select-option :value="308">308 Permanent Redirect</a-select-option>
      </a-select>
    </a-form-item>
    <a-form-item label="重定向目标 Location">
      <a-input v-model:value="formState.location" placeholder="例如: https://example.com/new-path" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// Redirect 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  status: 302,
  location: '',
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['status', 'location'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.status = Number(obj.status ?? 302);
      formState.location = typeof obj.location === 'string' ? obj.location : '';
    },
    toObject: () => ({
      status: formState.status,
      location: formState.location,
    }),
  }
);
</script>
