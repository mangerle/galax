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
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// Redirect 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  status: 302,
  location: ''
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.status = obj?.status ?? 302;
    formState.location = obj?.location || '';
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  emit('update:modelValue', jsYaml.dump({ status: formState.status, location: formState.location }));
};

// 外部 YAML 变化同步到表单;空配置则回填默认 YAML
watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);
</script>
