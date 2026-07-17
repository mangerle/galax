<template>
  <div>
    <a-form-item label="限流算法">
      <a-radio-group v-model:value="formState.algo_type" button-style="solid" @change="syncFormToYaml" style="width: 100%">
        <a-radio-button value="TokenBucket" style="width: 50%; text-align: center">令牌桶 (TokenBucket)</a-radio-button>
        <a-radio-button value="SlidingWindow" style="width: 50%; text-align: center">滑动窗口 (SlidingWindow)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <div v-if="formState.algo_type === 'TokenBucket'" class="dynamic-form-row" style="margin-bottom: 24px">
      <a-row :gutter="16">
        <a-col :span="12">
          <a-form-item label="令牌桶容量">
            <a-input-number v-model:value="formState.capacity" :min="1" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="每秒补充速率">
            <a-input-number v-model:value="formState.refill_rate" :min="1" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <div v-else class="dynamic-form-row" style="margin-bottom: 24px">
      <a-row :gutter="16">
        <a-col :span="12">
          <a-form-item label="时间窗口时长 (毫秒)">
            <a-input-number v-model:value="formState.window_ms" :min="1" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="窗口内最大请求数">
            <a-input-number v-model:value="formState.max_requests" :min="1" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <a-form-item label="限流 Key 维度">
      <a-select v-model:value="formState.key_type" @change="syncFormToYaml" style="width: 100%">
        <a-select-option value="None">不区分请求方 (全局限流)</a-select-option>
        <a-select-option value="Ip">按客户端 IP 分别限流</a-select-option>
        <a-select-option value="Header">按特定请求头值分别限流</a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item v-if="formState.key_type === 'Header'" label="请求头名称" name="key_header_name" :rules="[{ required: true, message: '请输入请求头名称' }]">
      <a-input v-model:value="formState.key_header_name" placeholder="例如: X-User-Id" @change="syncFormToYaml" />
    </a-form-item>

    <a-row :gutter="16">
      <a-col :span="24">
        <a-form-item label="限流拦截 HTTP 状态码">
          <a-input-number v-model:value="formState.rejected_status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="限流拦截返回响应体 (JSON)">
      <a-textarea v-model:value="formState.rejected_message" :rows="3" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

// RateLimit 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const DEFAULT_REJECTED_MESSAGE = '{"error": "Too Many Requests", "message": "请求过于频繁,请稍后再试"}';

const formState = reactive({
  algo_type: 'TokenBucket',
  capacity: 100,
  refill_rate: 10,
  window_ms: 1000,
  max_requests: 10,
  key_type: 'Ip',
  key_header_name: '',
  rejected_status: 429,
  rejected_message: DEFAULT_REJECTED_MESSAGE
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    const algo = obj?.algorithm || {};
    formState.algo_type = algo.type || 'TokenBucket';
    formState.capacity = algo.capacity ?? 100;
    formState.refill_rate = algo.refill_rate ?? 10;
    formState.window_ms = algo.window_ms ?? 1000;
    formState.max_requests = algo.max_requests ?? 10;

    const keySpec = obj?.key;
    if (!keySpec) {
      formState.key_type = 'None';
      formState.key_header_name = '';
    } else {
      formState.key_type = keySpec.type || 'Ip';
      formState.key_header_name = keySpec.name || '';
    }

    formState.rejected_status = obj?.rejected_status ?? 429;
    formState.rejected_message = obj?.rejected_message ?? DEFAULT_REJECTED_MESSAGE;
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  const algo: any = { type: formState.algo_type };
  if (formState.algo_type === 'TokenBucket') {
    algo.capacity = formState.capacity;
    algo.refill_rate = formState.refill_rate;
  } else {
    algo.window_ms = formState.window_ms;
    algo.max_requests = formState.max_requests;
  }

  let keySpec: any = null;
  if (formState.key_type !== 'None') {
    keySpec = { type: formState.key_type };
    if (formState.key_type === 'Header') {
      keySpec.name = formState.key_header_name;
    }
  }

  emit('update:modelValue', jsYaml.dump({
    algorithm: algo,
    key: keySpec,
    rejected_status: formState.rejected_status,
    rejected_message: formState.rejected_message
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

<style scoped>
.dynamic-form-row {
  border: 1px solid #f0f0f0;
  padding: 12px 16px 0 16px;
  border-radius: 6px;
  background: #fafafa;
  margin-bottom: 12px;
}
</style>
