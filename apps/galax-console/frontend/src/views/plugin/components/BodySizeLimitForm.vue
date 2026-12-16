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
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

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

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['max_request_size', 'max_response_size'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.max_request_size =
        obj.max_request_size !== undefined && obj.max_request_size !== null
          ? Number(obj.max_request_size)
          : null;
      formState.max_response_size =
        obj.max_response_size !== undefined && obj.max_response_size !== null
          ? Number(obj.max_response_size)
          : null;
    },
    toObject: () => {
      const obj: Record<string, unknown> = {};
      if (formState.max_request_size !== null && formState.max_request_size !== undefined) {
        obj.max_request_size = formState.max_request_size;
      }
      if (formState.max_response_size !== null && formState.max_response_size !== undefined) {
        obj.max_response_size = formState.max_response_size;
      }
      return obj;
    },
  }
);
</script>
