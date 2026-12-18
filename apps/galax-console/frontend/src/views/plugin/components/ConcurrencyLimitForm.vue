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

    <a-form-item v-if="formState.key_type === 'ip'" label="信任 X-Forwarded-For">
      <a-switch v-model:checked="formState.trust_x_forwarded_for" @change="syncFormToYaml" />
      <span style="margin-left: 8px; color: rgba(0,0,0,0.45)">仅当直连对端命中可信代理列表时才采信 X-Forwarded-For / X-Real-IP</span>
    </a-form-item>

    <a-form-item v-if="formState.key_type === 'ip' && formState.trust_x_forwarded_for" label="可信代理列表 (Trusted Proxies)">
      <a-select
        v-model:value="formState.trusted_proxies"
        mode="tags"
        style="width: 100%"
        placeholder="输入反代 IP 或网段并按回车，例如: 10.0.0.0/8"
        @change="syncFormToYaml"
      />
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
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  max_concurrency: number;
  key_type: 'global' | 'ip';
  trust_x_forwarded_for: boolean;
  trusted_proxies: string[];
  reject_status: number;
  reject_message: string;
}>({
  max_concurrency: 100,
  key_type: 'global',
  trust_x_forwarded_for: false,
  trusted_proxies: [],
  reject_status: 503,
  reject_message: 'Service Unavailable: concurrency limit exceeded',
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'max_concurrency',
      'key_type',
      'trust_x_forwarded_for',
      'trusted_proxies',
      'reject_status',
      'reject_message',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.max_concurrency = typeof obj.max_concurrency === 'number' ? obj.max_concurrency : 100;
      formState.key_type = obj.key_type === 'ip' ? 'ip' : 'global';
      formState.trust_x_forwarded_for = obj.trust_x_forwarded_for === true;
      formState.trusted_proxies = Array.isArray(obj.trusted_proxies)
        ? (obj.trusted_proxies as string[])
        : [];
      formState.reject_status = typeof obj.reject_status === 'number' ? obj.reject_status : 503;
      formState.reject_message =
        typeof obj.reject_message === 'string'
          ? obj.reject_message
          : 'Service Unavailable: concurrency limit exceeded';
    },
    toObject: () => ({
      max_concurrency: formState.max_concurrency || 100,
      key_type: formState.key_type || 'global',
      trust_x_forwarded_for: formState.trust_x_forwarded_for,
      trusted_proxies: formState.trusted_proxies,
      reject_status: formState.reject_status || 503,
      reject_message: formState.reject_message || 'Service Unavailable: concurrency limit exceeded',
    }),
  }
);
</script>
