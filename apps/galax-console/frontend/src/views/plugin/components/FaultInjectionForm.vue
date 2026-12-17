<template>
  <div>
    <!-- 1. 延迟注入设置 -->
    <a-card size="small" style="margin-bottom: 16px">
      <template #title>
        <span style="font-weight: 600">延迟注入 (Delay Fault)</span>
      </template>
      <template #extra>
        <a-switch v-model:checked="formState.enable_delay" @change="syncFormToYaml" />
      </template>

      <div v-if="formState.enable_delay">
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="触发概率 (%)">
              <a-input-number
                v-model:value="formState.delay_percentage"
                :min="0"
                :max="100"
                :step="0.1"
                style="width: 100%"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="延迟模式">
              <a-radio-group
                v-model:value="formState.delay_mode"
                button-style="solid"
                style="width: 100%"
                @change="syncFormToYaml"
              >
                <a-radio-button value="fixed" style="width: 50%; text-align: center">固定延迟</a-radio-button>
                <a-radio-button value="random" style="width: 50%; text-align: center">随机区间</a-radio-button>
              </a-radio-group>
            </a-form-item>
          </a-col>
        </a-row>

        <a-form-item v-if="formState.delay_mode === 'fixed'" label="延迟时间 (毫秒)">
          <a-input-number
            v-model:value="formState.delay_ms"
            :min="0"
            style="width: 100%"
            placeholder="例如: 2000"
            @change="syncFormToYaml"
          />
        </a-form-item>
        <a-row v-else :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="最小延迟 (毫秒)">
              <a-input-number
                v-model:value="formState.delay_min_ms"
                :min="0"
                style="width: 100%"
                placeholder="例如: 500"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="最大延迟 (毫秒)">
              <a-input-number
                v-model:value="formState.delay_max_ms"
                :min="0"
                style="width: 100%"
                placeholder="例如: 3000"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </div>
      <div v-else style="color: #8c8c8c; text-align: center; padding: 12px 0">
        未开启延迟注入
      </div>
    </a-card>

    <!-- 2. 错误中断设置 -->
    <a-card size="small" style="margin-bottom: 16px">
      <template #title>
        <span style="font-weight: 600">错误中断短路 (Abort Fault)</span>
      </template>
      <template #extra>
        <a-switch v-model:checked="formState.enable_abort" @change="syncFormToYaml" />
      </template>

      <div v-if="formState.enable_abort">
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="触发概率 (%)">
              <a-input-number
                v-model:value="formState.abort_percentage"
                :min="0"
                :max="100"
                :step="0.1"
                style="width: 100%"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="HTTP 状态码">
              <a-select
                v-model:value="formState.abort_status"
                style="width: 100%"
                @change="syncFormToYaml"
              >
                <a-select-option :value="500">500 Internal Server Error</a-select-option>
                <a-select-option :value="502">502 Bad Gateway</a-select-option>
                <a-select-option :value="503">503 Service Unavailable</a-select-option>
                <a-select-option :value="504">504 Gateway Timeout</a-select-option>
                <a-select-option :value="400">400 Bad Request</a-select-option>
                <a-select-option :value="403">403 Forbidden</a-select-option>
              </a-select>
            </a-form-item>
          </a-col>
        </a-row>

        <a-form-item label="错误响应消息 (body)">
          <a-input
            v-model:value="formState.abort_body"
            placeholder="例如: Service Unavailable (Fault Injected)"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </div>
      <div v-else style="color: #8c8c8c; text-align: center; padding: 12px 0">
        未开启错误中断短路
      </div>
    </a-card>

    <!-- 3. Header 匹配过滤条件 -->
    <a-card size="small">
      <template #title>
        <span style="font-weight: 600">测试 Header 条件匹配 (Header Match)</span>
      </template>
      <template #extra>
        <a-switch v-model:checked="formState.enable_match_header" @change="syncFormToYaml" />
      </template>

      <div v-if="formState.enable_match_header">
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="Header 键名 (Key)">
              <a-input
                v-model:value="formState.match_header_name"
                placeholder="例如: X-Chaos-Test"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="Header 期望值 (Value, 可选)">
              <a-input
                v-model:value="formState.match_header_value"
                placeholder="例如: true (留空则只要包含 Header 即匹配)"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </div>
      <div v-else style="color: #8c8c8c; text-align: center; padding: 12px 0">
        对所有请求生效 (未限定 Header)
      </div>
    </a-card>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  enable_delay: false,
  delay_percentage: 10.0,
  delay_mode: 'fixed' as 'fixed' | 'random',
  delay_ms: 2000,
  delay_min_ms: 500,
  delay_max_ms: 3000,

  enable_abort: false,
  abort_percentage: 5.0,
  abort_status: 503,
  abort_body: 'Fault Injected by Gateway',

  enable_match_header: false,
  match_header_name: 'X-Chaos-Test',
  match_header_value: 'true',
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['delay', 'abort', 'match_header'],
    emitOnEmpty: false,
    fromObject: (obj, isEmpty) => {
      if (isEmpty) {
        formState.enable_delay = false;
        formState.enable_abort = false;
        formState.enable_match_header = false;
        return;
      }
      if (obj.delay && typeof obj.delay === 'object' && !Array.isArray(obj.delay)) {
        const delay = obj.delay as Record<string, unknown>;
        formState.enable_delay = true;
        formState.delay_percentage = Number(delay.percentage ?? 10.0);
        formState.delay_mode = delay.mode === 'random' ? 'random' : 'fixed';
        formState.delay_ms = Number(delay.ms ?? 2000);
        formState.delay_min_ms = Number(delay.min_ms ?? 500);
        formState.delay_max_ms = Number(delay.max_ms ?? 3000);
      } else {
        formState.enable_delay = false;
      }

      if (obj.abort && typeof obj.abort === 'object' && !Array.isArray(obj.abort)) {
        const abort = obj.abort as Record<string, unknown>;
        formState.enable_abort = true;
        formState.abort_percentage = Number(abort.percentage ?? 5.0);
        formState.abort_status = Number(abort.status ?? 503);
        formState.abort_body =
          typeof abort.body === 'string' ? abort.body : 'Fault Injected by Gateway';
      } else {
        formState.enable_abort = false;
      }

      if (
        obj.match_header &&
        typeof obj.match_header === 'object' &&
        !Array.isArray(obj.match_header)
      ) {
        const matchHeader = obj.match_header as Record<string, unknown>;
        formState.enable_match_header = true;
        formState.match_header_name =
          typeof matchHeader.name === 'string' && matchHeader.name
            ? matchHeader.name
            : 'X-Chaos-Test';
        formState.match_header_value =
          typeof matchHeader.value === 'string' ? matchHeader.value : '';
      } else {
        formState.enable_match_header = false;
      }
    },
    toObject: () => {
      const configObj: Record<string, unknown> = {};

      if (formState.enable_delay) {
        const delayObj: Record<string, unknown> = {
          percentage: formState.delay_percentage ?? 0,
          mode: formState.delay_mode,
        };
        if (formState.delay_mode === 'fixed') {
          delayObj.ms = formState.delay_ms ?? 0;
        } else {
          delayObj.min_ms = formState.delay_min_ms ?? 0;
          delayObj.max_ms = formState.delay_max_ms ?? 0;
        }
        configObj.delay = delayObj;
      }

      if (formState.enable_abort) {
        const abortObj: Record<string, unknown> = {
          percentage: formState.abort_percentage ?? 0,
          status: formState.abort_status ?? 503,
        };
        if (formState.abort_body) {
          abortObj.body = formState.abort_body;
        }
        configObj.abort = abortObj;
      }

      if (formState.enable_match_header && formState.match_header_name) {
        const matchHeaderObj: Record<string, unknown> = {
          name: formState.match_header_name,
        };
        if (formState.match_header_value) {
          matchHeaderObj.value = formState.match_header_value;
        }
        configObj.match_header = matchHeaderObj;
      }

      return configObj;
    },
  }
);
</script>

<style scoped>
.ant-card :deep(.ant-card-head) {
  background-color: var(--color-bg-subtle);
}
</style>
