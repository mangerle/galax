<template>
  <div>
    <a-form-item label="注入的 Header 键名">
      <a-input v-model:value="formState.header_name" placeholder="例如: X-Request-ID" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="ID 生成算法">
      <a-select v-model:value="formState.algorithm" style="width: 100%" @change="syncFormToYaml">
        <a-select-option value="uuid">标准 UUID v4 (带横杠)</a-select-option>
        <a-select-option value="short_uuid">短格式 UUID v4 (无横杠)</a-select-option>
      </a-select>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// RequestId 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  header_name: 'X-Request-ID',
  algorithm: 'uuid'
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.header_name = obj?.header_name ?? 'X-Request-ID';
    formState.algorithm = obj?.algorithm ?? 'uuid';
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  emit('update:modelValue', jsYaml.dump({ header_name: formState.header_name, algorithm: formState.algorithm }));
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
