<template>
  <div>
    <a-form-item label="校验失败 HTTP 状态码" tooltip="校验不通过或 JSON 非法时返回给客户端的 HTTP 状态码，通常为 400 或 422">
      <a-input-number
        v-model:value="formState.reject_status"
        :min="200"
        :max="599"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="返回详细错误信息 (Verbose Error)" tooltip="开启后将在响应体中返回每个校验失败字段的具体 JSON 路径与错误说明">
      <a-switch
        v-model:checked="formState.verbose_error"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="请求体大小限制上限 (单位: 字节)" tooltip="超过该大小的请求体将跳过 Schema 校验直接放行，避免大 Body 拖慢网关">
      <a-input-number
        v-model:value="formState.max_body_size"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="JSON Schema 定义 (YAML/JSON 格式)" required tooltip="定义标准的 JSON Schema 规范">
      <a-textarea
        v-model:value="schemaText"
        :rows="10"
        style="font-family: monospace; font-size: 13px"
        placeholder="type: object&#10;required: [name, age]&#10;properties:&#10;  name:&#10;    type: string&#10;  age:&#10;    type: integer"
        @blur="handleSchemaBlur"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, ref, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const defaultSchemaObj = {
  type: 'object',
  required: ['name'],
  properties: {
    name: { type: 'string', minLength: 1 },
    age: { type: 'integer', minimum: 0 },
  },
};

const formState = reactive({
  reject_status: 400,
  verbose_error: true,
  max_body_size: 1048576,
});

const schemaText = ref(jsYaml.dump(defaultSchemaObj));

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.reject_status = obj.reject_status ?? 400;
      formState.verbose_error = obj.verbose_error ?? true;
      formState.max_body_size = obj.max_body_size ?? 1048576;
      if (obj.schema !== undefined) {
        schemaText.value = jsYaml.dump(obj.schema);
      }
    }
  } catch (e) {
    // 忽略错误
  }
};

const handleSchemaBlur = () => {
  syncFormToYaml();
};

const syncFormToYaml = () => {
  let parsedSchema: any = defaultSchemaObj;
  try {
    if (schemaText.value.trim()) {
      parsedSchema = jsYaml.load(schemaText.value);
    }
  } catch (e) {
    // 若用户输入暂不合规，先保留原始文本或兜底
  }

  const obj: Record<string, any> = {
    schema: parsedSchema,
    reject_status: formState.reject_status,
    verbose_error: formState.verbose_error,
    max_body_size: formState.max_body_size,
  };
  emit('update:modelValue', jsYaml.dump(obj));
};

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
