<template>
  <div>
    <a-form-item label="匹配的灰度发布 Header 键">
      <a-input v-model:value="formState.header_name" placeholder="例如: X-Beta-User" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// GrayRelease 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  header_name: 'X-Beta'
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.header_name = obj?.header_name || '';
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  emit('update:modelValue', jsYaml.dump({ header_name: formState.header_name }));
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
