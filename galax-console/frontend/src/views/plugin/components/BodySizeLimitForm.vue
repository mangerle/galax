<template>
  <div>
    <a-form-item label="请求体最大大小 (单位: 字节, 清空则不限)">
      <a-input-number
        v-model:value="formState.max_request_size"
        :min="0"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>
    <a-form-item label="响应体最大大小 (单位: 字节, 清空则不限)">
      <a-input-number
        v-model:value="formState.max_response_size"
        :min="0"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// BodySizeLimit 表单组件:通过 v-model 与父组件交换 YAML 字符串。
// max_request_size / max_response_size 均可选,null 表示不限该方向。
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  max_request_size: number | null;
  max_response_size: number | null;
}>({
  max_request_size: 1048576,
  max_response_size: 10485760,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.max_request_size = obj?.max_request_size ?? 1048576;
    formState.max_response_size = obj?.max_response_size ?? 10485760;
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, number> = {};
  if (formState.max_request_size != null) {
    obj.max_request_size = formState.max_request_size;
  }
  if (formState.max_response_size != null) {
    obj.max_response_size = formState.max_response_size;
  }
  emit('update:modelValue', jsYaml.dump(obj));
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
