<template>
  <div>
    <a-form-item label="IP 白名单 (Allow List)">
      <a-select v-model:value="formState.allow_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车，例如: 192.168.1.100 或 10.0.0.0/24" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="IP 黑名单 (Deny List)">
      <a-select v-model:value="formState.deny_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// IPRestriction 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  allow_list: [] as string[],
  deny_list: [] as string[]
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.allow_list = Array.isArray(obj?.allow_list) ? obj.allow_list : [];
    formState.deny_list = Array.isArray(obj?.deny_list) ? obj.deny_list : [];
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  emit('update:modelValue', jsYaml.dump({
    allow_list: formState.allow_list,
    deny_list: formState.deny_list
  }));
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
