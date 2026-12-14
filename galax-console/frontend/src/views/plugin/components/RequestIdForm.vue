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
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// RequestId 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  header_name: 'X-Request-ID',
  algorithm: 'uuid',
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['header_name', 'algorithm'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.header_name =
        typeof obj.header_name === 'string' && obj.header_name ? obj.header_name : 'X-Request-ID';
      formState.algorithm =
        typeof obj.algorithm === 'string' && obj.algorithm ? obj.algorithm : 'uuid';
    },
    toObject: () => ({
      header_name: formState.header_name,
      algorithm: formState.algorithm,
    }),
  }
);
</script>
