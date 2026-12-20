<template>
  <div class="retry-form">
    <a-form-item label="自定义上游重试策略">
      <div class="switch-row">
        <span>{{ enableHint }}</span>
        <a-switch
          :checked="enabled"
          @update:checked="(v: unknown) => emit('update:enabled', Boolean(v))"
        />
      </div>
    </a-form-item>

    <template v-if="enabled">
      <a-row :gutter="16">
        <a-col :xs="24" :sm="8">
          <a-form-item label="最大重试次数 (0~10)">
            <a-input-number v-model:value="modelValue.max_retries" :min="0" :max="10" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="建连失败重试">
            <a-switch v-model:checked="modelValue.on_connect" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="读/写超时重试">
            <a-switch v-model:checked="modelValue.on_timeout" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item
        label="允许重试的 HTTP 方法"
        tooltip="留空时状态码/超时重试仅放行幂等方法（GET/HEAD/OPTIONS），gRPC 状态码默认放行 POST"
      >
        <a-select
          v-model:value="modelValue.methods"
          mode="multiple"
          placeholder="留空采用默认安全白名单"
          allow-clear
        >
          <a-select-option v-for="m in methodOptions" :key="m" :value="m">{{ m }}</a-select-option>
        </a-select>
      </a-form-item>

      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="HTTP 重试状态码 (400~599)" tooltip="逗号分隔，例如 502, 503, 504">
            <a-input v-model:value="modelValue.on_status_text" placeholder="如 502, 503, 504" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="gRPC 重试状态码 (1~16)" tooltip="逗号分隔，例如 14(UNAVAILABLE), 4(DEADLINE_EXCEEDED)">
            <a-input v-model:value="modelValue.on_grpc_status_text" placeholder="如 14, 4, 8" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-row :gutter="16">
        <a-col :xs="24" :sm="8">
          <a-form-item label="初始退避 (ms)">
            <a-input-number v-model:value="modelValue.backoff_ms" :min="0" :max="30000" style="width: 100%" placeholder="默认 0" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="最大退避 (ms)">
            <a-input-number v-model:value="modelValue.max_backoff_ms" :min="0" :max="60000" style="width: 100%" placeholder="默认 1000" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="总重试预算 (ms)">
            <a-input-number v-model:value="modelValue.total_budget_ms" :min="1" :max="300000" style="width: 100%" placeholder="可选" />
          </a-form-item>
        </a-col>
      </a-row>
    </template>
  </div>
</template>

<script setup lang="ts">
import type { RetryFormModel } from '../utils/upstreamRetry';

const methodOptions = ['GET', 'HEAD', 'OPTIONS', 'PUT', 'DELETE', 'POST', 'PATCH'];

withDefaults(
  defineProps<{
    enabled: boolean;
    modelValue: RetryFormModel;
    enableHint?: string;
  }>(),
  {
    enableHint: '开启后可配置状态码/gRPC 重试、退避间隔与单请求总重试时间预算',
  }
);

const emit = defineEmits<{
  (e: 'update:enabled', value: boolean): void;
}>();
</script>
