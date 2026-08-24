<template>
  <div>
    <a-form-item label="gRPC 状态码自动转 HTTP 状态码" tooltip="开启后将上游 gRPC 业务错误码自动转换为对应的标准 HTTP 错误状态码（例如 UNAVAILABLE -> 503, UNAUTHENTICATED -> 401）；关闭则保持原生 gRPC HTTP 200 Trailers 透传">
      <a-switch
        v-model:checked="formState.status_mapping"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="在日志中记录 gRPC 状态与错误详情" tooltip="在 Access Log 与系统运行日志中输出 grpc-status 与 grpc-message 详细文本">
      <a-switch
        v-model:checked="formState.log_details"
        @change="syncFormToYaml"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  status_mapping: boolean;
  log_details: boolean;
}>({
  status_mapping: false,
  log_details: true,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.status_mapping = obj.status_mapping === true;
      formState.log_details = obj.log_details !== false;
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    status_mapping: formState.status_mapping,
    log_details: formState.log_details,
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
