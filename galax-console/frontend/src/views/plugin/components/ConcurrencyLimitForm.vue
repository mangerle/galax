<template>
  <div>
    <a-form-item label="最大在途并发请求数 (Max Concurrency)" required tooltip="允许同时处于网关处理周期中的最大连接/在途请求数">
      <a-input-number
        v-model:value="formState.max_concurrency"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="并发限制维度 (Key Type)" tooltip="Global 为网关当前路由下的总并发，Ip 为按每个客户端真实 IP 独立限制并发">
      <a-radio-group v-model:value="formState.key_type" @change="syncFormToYaml">
        <a-radio value="global">全局总并发限制 (Global)</a-radio>
        <a-radio value="ip">客户端 IP 独立限制 (Ip)</a-radio>
      </a-radio-group>
    </a-form-item>

    <a-form-item label="拒绝响应状态码" tooltip="超出并发上限时立即返回给客户端的 HTTP 状态码（默认 503 Service Unavailable）">
      <a-input-number
        v-model:value="formState.reject_status"
        :min="400"
        :max="599"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="拒绝提示消息" tooltip="拦截时返回给客户端的错误描述文本">
      <a-input
        v-model:value="formState.reject_message"
        placeholder="Service Unavailable: concurrency limit exceeded"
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
  max_concurrency: number;
  key_type: 'global' | 'ip';
  reject_status: number;
  reject_message: string;
}>({
  max_concurrency: 100,
  key_type: 'global',
  reject_status: 503,
  reject_message: 'Service Unavailable: concurrency limit exceeded',
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.max_concurrency = obj.max_concurrency ?? 100;
      formState.key_type = obj.key_type === 'ip' ? 'ip' : 'global';
      formState.reject_status = obj.reject_status ?? 503;
      formState.reject_message = obj.reject_message ?? 'Service Unavailable: concurrency limit exceeded';
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    max_concurrency: formState.max_concurrency || 100,
    key_type: formState.key_type || 'global',
    reject_status: formState.reject_status || 503,
    reject_message: formState.reject_message || 'Service Unavailable: concurrency limit exceeded',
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
