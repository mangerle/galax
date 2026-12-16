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
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  status_mapping: boolean;
  log_details: boolean;
}>({
  status_mapping: false,
  log_details: true,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['status_mapping', 'log_details'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.status_mapping = obj.status_mapping === true;
      formState.log_details = obj.log_details !== false;
    },
    toObject: () => ({
      status_mapping: formState.status_mapping,
      log_details: formState.log_details,
    }),
  }
);
</script>
