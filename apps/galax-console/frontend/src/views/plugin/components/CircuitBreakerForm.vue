<template>
  <div>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="失败率触发阈值 (0 ~ 1)">
          <a-input-number v-model:value="formState.failure_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="慢调用率触发阈值 (0 ~ 1)">
          <a-input-number v-model:value="formState.slow_call_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="慢调用判定时间 (毫秒)">
          <a-input-number v-model:value="formState.slow_call_duration_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="滑动窗口记录大小">
          <a-input-number v-model:value="formState.sliding_window_size" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="最小触发熔断调用次数">
          <a-input-number v-model:value="formState.minimum_number_of_calls" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="熔断打开等待恢复时长 (秒)">
          <a-input-number v-model:value="formState.wait_duration_in_open_state" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="半开状态探测超时时间 (毫秒)">
          <a-input-number v-model:value="formState.probe_timeout_ms" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="半开连续成功恢复阈值">
          <a-input-number v-model:value="formState.half_open_success_threshold" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-form-item label="降级 HTTP 状态码">
      <a-input-number v-model:value="formState.fallback_status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="降级返回响应体 (JSON 字符串)">
      <a-textarea v-model:value="formState.fallback_body" :rows="3" placeholder='例如: {"error": "Service Unavailable"}' @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const DEFAULT_FALLBACK_BODY = '{"error": "Service Unavailable", "message": "服务熔断降级中,请稍后再试"}';

const formState = reactive({
  failure_rate_threshold: 0.5,
  slow_call_rate_threshold: 0.5,
  slow_call_duration_ms: 1000,
  sliding_window_size: 20,
  minimum_number_of_calls: 10,
  wait_duration_in_open_state: 15,
  probe_timeout_ms: 5000,
  half_open_success_threshold: 1,
  fallback_status: 503,
  fallback_body: DEFAULT_FALLBACK_BODY,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'failure_rate_threshold',
      'slow_call_rate_threshold',
      'slow_call_duration_ms',
      'sliding_window_size',
      'minimum_number_of_calls',
      'wait_duration_in_open_state',
      'probe_timeout_ms',
      'half_open_success_threshold',
      'fallback_status',
      'fallback_body',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.failure_rate_threshold = Number(obj.failure_rate_threshold ?? 0.5);
      formState.slow_call_rate_threshold = Number(obj.slow_call_rate_threshold ?? 0.5);
      formState.slow_call_duration_ms = Number(obj.slow_call_duration_ms ?? 1000);
      formState.sliding_window_size = Number(obj.sliding_window_size ?? 20);
      formState.minimum_number_of_calls = Number(obj.minimum_number_of_calls ?? 10);
      formState.wait_duration_in_open_state = Number(obj.wait_duration_in_open_state ?? 15);
      formState.probe_timeout_ms = Number(obj.probe_timeout_ms ?? 5000);
      formState.half_open_success_threshold = Number(obj.half_open_success_threshold ?? 1);
      formState.fallback_status = Number(obj.fallback_status ?? 503);
      formState.fallback_body =
        typeof obj.fallback_body === 'string' ? obj.fallback_body : DEFAULT_FALLBACK_BODY;
    },
    toObject: () => ({
      failure_rate_threshold: formState.failure_rate_threshold,
      slow_call_rate_threshold: formState.slow_call_rate_threshold,
      slow_call_duration_ms: formState.slow_call_duration_ms,
      sliding_window_size: formState.sliding_window_size,
      minimum_number_of_calls: formState.minimum_number_of_calls,
      wait_duration_in_open_state: formState.wait_duration_in_open_state,
      probe_timeout_ms: formState.probe_timeout_ms,
      half_open_success_threshold: formState.half_open_success_threshold,
      fallback_status: formState.fallback_status,
      fallback_body: formState.fallback_body,
    }),
  }
);
</script>
