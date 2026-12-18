<template>
  <div>
    <a-form-item
      label="影子服务地址 (Target)"
      required
      tooltip="影子服务的完整 HTTP/HTTPS 地址，例如 http://shadow-backend:8080"
    >
      <a-input
        v-model:value="formState.target"
        placeholder="http://shadow-backend:8080"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item
      label="镜像采样率 (Sample Rate)"
      tooltip="0.0 ~ 1.0，1.0 表示 100% 全量镜像"
    >
      <a-row :gutter="[16, 0]">
        <a-col :span="16">
          <Slider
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
            class="field-full"
            :min="0"
            :max="1"
            :step="0.05"
            @change="syncFormToYaml"
          />
        </a-col>
      </a-row>
    </a-form-item>

    <a-form-item
      label="是否镜像请求体 (Mirror Body)"
      tooltip="开启后将缓冲并复制 POST/PUT 等请求体发送给影子服务"
    >
      <a-switch v-model:checked="formState.mirror_body" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item
      v-if="formState.mirror_body"
      label="请求体缓冲大小上限 (单位: 字节)"
      tooltip="超过该大小的请求体将放弃镜像其 body"
    >
      <a-input-number
        v-model:value="formState.body_limit"
        class="field-full"
        :min="1"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="[16, 0]">
      <a-col :xs="24" :sm="12">
        <a-form-item label="影子请求超时时间 (单位: 秒)">
          <a-input-number
            v-model:value="formState.timeout_secs"
            class="field-full"
            :min="1"
            :max="300"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item
          label="最大并发镜像任务数"
          tooltip="允许同时在途的镜像任务上限（默认 1024），超出时主动丢弃防止内存膨胀"
        >
          <a-input-number
            v-model:value="formState.max_concurrent_mirrors"
            class="field-full"
            :min="1"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item
      label="额外剥离的敏感请求头 (Strip Headers)"
      tooltip="转发给影子服务前自动移除的自定义请求头列表"
    >
      <a-select
        v-model:value="formState.strip_headers"
        mode="tags"
        class="field-full"
        placeholder="输入请求头名后回车，例如 X-Api-Key, X-Internal-Token"
        @change="syncFormToYaml"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { Slider } from 'ant-design-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  target: string;
  sample_rate: number;
  mirror_body: boolean;
  body_limit: number;
  timeout_secs: number;
  max_concurrent_mirrors: number;
  strip_headers: string[];
}>({
  target: 'http://shadow-backend:8080',
  sample_rate: 1.0,
  mirror_body: false,
  body_limit: 1048576,
  timeout_secs: 5,
  max_concurrent_mirrors: 1024,
  strip_headers: [],
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'target',
      'sample_rate',
      'mirror_body',
      'body_limit',
      'timeout_secs',
      'max_concurrent_mirrors',
      'strip_headers',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.target =
        typeof obj.target === 'string' && obj.target ? obj.target : 'http://shadow-backend:8080';
      formState.sample_rate = Number(obj.sample_rate ?? 1.0);
      formState.mirror_body = obj.mirror_body === true;
      formState.body_limit = Number(obj.body_limit ?? 1048576);
      formState.timeout_secs = Number(obj.timeout_secs ?? 5);
      formState.max_concurrent_mirrors = Number(obj.max_concurrent_mirrors ?? 1024);
      formState.strip_headers = Array.isArray(obj.strip_headers)
        ? obj.strip_headers.map(String)
        : [];
    },
    toObject: () => {
      const stripHeaders = formState.strip_headers.map((h) => h.trim()).filter(Boolean);
      const obj: Record<string, unknown> = {
        target: formState.target || 'http://shadow-backend:8080',
        sample_rate: formState.sample_rate,
        mirror_body: formState.mirror_body,
        body_limit: formState.body_limit,
        timeout_secs: formState.timeout_secs,
        max_concurrent_mirrors: formState.max_concurrent_mirrors || 1024,
      };
      if (stripHeaders.length > 0) {
        obj.strip_headers = stripHeaders;
      }
      return obj;
    },
  }
);
</script>
