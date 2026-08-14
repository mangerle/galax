<template>
  <div>
    <a-form-item label="影子服务地址 (Target)" required tooltip="影子服务的完整 HTTP/HTTPS 地址，例如 http://shadow-backend:8080">
      <a-input
        v-model:value="formState.target"
        placeholder="http://shadow-backend:8080"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="镜像采样率 (Sample Rate)" tooltip="0.0 ~ 1.0，1.0 表示 100% 全量镜像">
      <a-row :gutter="16">
        <a-col :span="16">
          <a-slider
            v-model:value="formState.sample_rate"
            :min="0"
            :max="1"
            :step="0.05"
            @change="syncFormToYaml"
          />
        </a-col>
        <a-col :span="8">
          <a-input-number
            v-model:value="formState.sample_rate"
            :min="0"
            :max="1"
            :step="0.05"
            style="width: 100%"
            @change="syncFormToYaml"
          />
        </a-col>
      </a-row>
    </a-form-item>

    <a-form-item label="是否镜像请求体 (Mirror Body)" tooltip="开启后将缓冲并复制 POST/PUT 等请求体发送给影子服务">
      <a-switch
        v-model:checked="formState.mirror_body"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item v-if="formState.mirror_body" label="请求体缓冲大小上限 (单位: 字节)" tooltip="超过该大小的请求体将放弃镜像其 body">
      <a-input-number
        v-model:value="formState.body_limit"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="影子请求超时时间 (单位: 秒)">
      <a-input-number
        v-model:value="formState.timeout_secs"
        :min="1"
        :max="300"
        style="width: 100%"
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

const formState = reactive({
  target: 'http://shadow-backend:8080',
  sample_rate: 1.0,
  mirror_body: false,
  body_limit: 1048576,
  timeout_secs: 5,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.target = obj.target ?? 'http://shadow-backend:8080';
      formState.sample_rate = obj.sample_rate ?? 1.0;
      formState.mirror_body = obj.mirror_body ?? false;
      formState.body_limit = obj.body_limit ?? 1048576;
      formState.timeout_secs = obj.timeout_secs ?? 5;
    }
  } catch (e) {
    // 忽略解析错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    target: formState.target || 'http://shadow-backend:8080',
    sample_rate: formState.sample_rate,
    mirror_body: formState.mirror_body,
    body_limit: formState.body_limit,
    timeout_secs: formState.timeout_secs,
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
