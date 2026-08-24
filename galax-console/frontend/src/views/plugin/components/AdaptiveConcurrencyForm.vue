<template>
  <div>
    <a-form-item label="最小并发数 (Min Concurrency)" required tooltip="自适应并发调节的最小底线（默认 5），防止排队严重时过度缩容导致业务饥饿">
      <a-input-number
        v-model:value="formState.min_concurrency"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="最大并发数 (Max Concurrency)" required tooltip="自适应并发调节的最大物理硬上限（默认 1000）">
      <a-input-number
        v-model:value="formState.max_concurrency"
        :min="formState.min_concurrency"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="初始并发数 (Initial Concurrency)" required tooltip="网关刚启动或无统计数据时的初始并发配额（默认 20）">
      <a-input-number
        v-model:value="formState.initial_concurrency"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="采样请求窗口大小 (Sample Window Requests)" tooltip="触发一次 BBR 延迟梯度计算所需的样本请求数（默认 100）">
      <a-input-number
        v-model:value="formState.sample_window_requests"
        :min="5"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="增益步长缓冲系数 (Headroom)" tooltip="链路空闲无排队时，每次探测扩容的并发增益系数（默认 1.0）">
      <a-input-number
        v-model:value="formState.headroom"
        :min="0.1"
        :step="0.5"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="CPU 过载警戒水位 % (CPU Threshold)" tooltip="网关主机 CPU 使用率警戒线（如 85%），超过时触发分级丢弃；留空表示不联动 CPU 限制">
      <a-input-number
        v-model:value="formState.cpu_threshold"
        :min="1"
        :max="100"
        placeholder="例如 85 (可为空)"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="优先级请求头 (Priority Header)" tooltip="用于识别请求等级的 Header（默认 X-Request-Priority，支持 high/medium/low）">
      <a-input
        v-model:value="formState.priority_header"
        placeholder="X-Request-Priority"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="拒绝响应状态码" tooltip="过载或并发超限拦截时返回的 HTTP 状态码（默认 503）">
      <a-input-number
        v-model:value="formState.reject_status"
        :min="400"
        :max="599"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="拒绝提示消息" tooltip="拦截时返回的错误描述文本">
      <a-input
        v-model:value="formState.reject_message"
        placeholder="Service Unavailable: adaptive concurrency limit exceeded"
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
  min_concurrency: number;
  max_concurrency: number;
  initial_concurrency: number;
  sample_window_requests: number;
  headroom: number;
  cpu_threshold: number | undefined;
  priority_header: string;
  reject_status: number;
  reject_message: string;
}>({
  min_concurrency: 5,
  max_concurrency: 1000,
  initial_concurrency: 20,
  sample_window_requests: 100,
  headroom: 1.0,
  cpu_threshold: 85,
  priority_header: 'X-Request-Priority',
  reject_status: 503,
  reject_message: 'Service Unavailable: adaptive concurrency limit exceeded',
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.min_concurrency = obj.min_concurrency ?? 5;
      formState.max_concurrency = obj.max_concurrency ?? 1000;
      formState.initial_concurrency = obj.initial_concurrency ?? 20;
      formState.sample_window_requests = obj.sample_window_requests ?? 100;
      formState.headroom = obj.headroom ?? 1.0;
      formState.cpu_threshold = obj.cpu_threshold ?? undefined;
      formState.priority_header = obj.priority_header ?? 'X-Request-Priority';
      formState.reject_status = obj.reject_status ?? 503;
      formState.reject_message = obj.reject_message ?? 'Service Unavailable: adaptive concurrency limit exceeded';
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    min_concurrency: formState.min_concurrency || 5,
    max_concurrency: formState.max_concurrency || 1000,
    initial_concurrency: formState.initial_concurrency || 20,
    sample_window_requests: formState.sample_window_requests || 100,
    headroom: formState.headroom ?? 1.0,
    priority_header: formState.priority_header || 'X-Request-Priority',
    reject_status: formState.reject_status || 503,
    reject_message: formState.reject_message || 'Service Unavailable: adaptive concurrency limit exceeded',
  };

  if (formState.cpu_threshold !== undefined && formState.cpu_threshold !== null) {
    obj.cpu_threshold = formState.cpu_threshold;
  }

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
