<template>
  <div>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="失败率触发阈值 (0 ~ 1)">
          <a-input-number v-model:value="formState.failure_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="慢调用率触发阈值 (0 ~ 1)">
          <a-input-number v-model:value="formState.slow_call_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="慢调用判定时间 (毫秒)">
          <a-input-number v-model:value="formState.slow_call_duration_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="滑动窗口记录大小">
          <a-input-number v-model:value="formState.sliding_window_size" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="最小触发熔断调用次数">
          <a-input-number v-model:value="formState.minimum_number_of_calls" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="熔断打开等待恢复时长 (秒)">
          <a-input-number v-model:value="formState.wait_duration_in_open_state" :min="1" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-form-item label="半开状态探测超时时间 (毫秒)">
      <a-input-number v-model:value="formState.probe_timeout_ms" :min="1" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="降级 HTTP 状态码">
      <a-input-number v-model:value="formState.fallback_status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="降级返回响应体 (JSON 字符串)">
      <a-textarea v-model:value="formState.fallback_body" :rows="3" placeholder='例如: {"error": "Service Unavailable"}' @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// CircuitBreaker 表单组件:通过 v-model 与父组件交换 YAML 字符串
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
  fallback_status: 503,
  fallback_body: DEFAULT_FALLBACK_BODY
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.failure_rate_threshold = obj?.failure_rate_threshold ?? 0.5;
    formState.slow_call_rate_threshold = obj?.slow_call_rate_threshold ?? 0.5;
    formState.slow_call_duration_ms = obj?.slow_call_duration_ms ?? 1000;
    formState.sliding_window_size = obj?.sliding_window_size ?? 20;
    formState.minimum_number_of_calls = obj?.minimum_number_of_calls ?? 10;
    formState.wait_duration_in_open_state = obj?.wait_duration_in_open_state ?? 15;
    formState.probe_timeout_ms = obj?.probe_timeout_ms ?? 5000;
    formState.fallback_status = obj?.fallback_status ?? 503;
    formState.fallback_body = obj?.fallback_body ?? DEFAULT_FALLBACK_BODY;
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  emit('update:modelValue', jsYaml.dump({
    failure_rate_threshold: formState.failure_rate_threshold,
    slow_call_rate_threshold: formState.slow_call_rate_threshold,
    slow_call_duration_ms: formState.slow_call_duration_ms,
    sliding_window_size: formState.sliding_window_size,
    minimum_number_of_calls: formState.minimum_number_of_calls,
    wait_duration_in_open_state: formState.wait_duration_in_open_state,
    probe_timeout_ms: formState.probe_timeout_ms,
    fallback_status: formState.fallback_status,
    fallback_body: formState.fallback_body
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
