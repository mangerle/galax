<template>
  <div>
    <a-form-item label="默认缓存 TTL (单位: 秒)" tooltip="当上游未返回 Cache-Control 头时使用的默认缓存有效时长">
      <a-input-number
        v-model:value="formState.default_ttl_secs"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="最大缓存条目数 (Max Entries)" tooltip="LRU 缓存允许存放的最大条目数量">
      <a-input-number
        v-model:value="formState.max_entries"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="缓存池最大内存上限 (单位: 字节)" tooltip="响应缓存占用的最大内存上限，默认 512MB (536870912 字节)">
      <a-input-number
        v-model:value="formState.max_memory_bytes"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="单条缓存响应体大小上限 (单位: 字节)" tooltip="超过该大小的响应体将跳过缓存直接下发，避免超大文件占用内存">
      <a-input-number
        v-model:value="formState.max_body_size"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="可缓存的 HTTP 方法" tooltip="允许命中并生成缓存的 HTTP 请求方法">
      <a-checkbox-group
        v-model:value="formState.cacheable_methods"
        style="width: 100%"
        @change="syncFormToYaml"
      >
        <a-space size="large">
          <a-checkbox v-for="opt in methodOptions" :key="opt.value" :value="opt.value">
            <span style="font-weight: 500">{{ opt.label }}</span>
          </a-checkbox>
        </a-space>
      </a-checkbox-group>
    </a-form-item>


    <a-form-item label="可缓存的状态码列表" tooltip="允许缓存的上游 HTTP 状态码">
      <a-select
        v-model:value="formState.cacheable_status"
        mode="tags"
        placeholder="请输入状态码，例如 200, 301"
        style="width: 100%"
        @change="handleStatusChange"
      />
    </a-form-item>

    <a-form-item label="Query 参数区分维度 (Vary Query)" tooltip="开启后不同 Query 参数将生成独立缓存条目（自动按参数名排序规整化）">
      <a-switch
        v-model:checked="formState.vary_query"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="请求头区分维度 (Vary Headers)" tooltip="参与生成缓存 Key 的请求头列表（不区分大小写，例如 X-User、Accept-Language）">
      <a-select
        v-model:value="formState.vary_headers"
        mode="tags"
        placeholder="输入请求头名后回车，例如 X-User, Accept-Language"
        style="width: 100%"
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

const DEFAULT_MAX_MEMORY_BYTES = 512 * 1024 * 1024;

const methodOptions = [
  { label: 'GET', value: 'GET' },
  { label: 'HEAD', value: 'HEAD' },
  { label: 'POST', value: 'POST' },
];

const formState = reactive<{
  default_ttl_secs: number;
  max_entries: number;
  max_memory_bytes: number;
  max_body_size: number;
  cacheable_methods: string[];
  cacheable_status: (number | string)[];
  vary_query: boolean;
  vary_headers: string[];
}>({
  default_ttl_secs: 300,
  max_entries: 10000,
  max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
  max_body_size: 1048576,
  cacheable_methods: ['GET'],
  cacheable_status: [200],
  vary_query: true,
  vary_headers: [],
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'default_ttl_secs',
      'max_entries',
      'max_memory_bytes',
      'max_body_size',
      'cacheable_methods',
      'cacheable_status',
      'vary_query',
      'vary_headers',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.default_ttl_secs = Number(obj.default_ttl_secs ?? 300);
      formState.max_entries = Number(obj.max_entries ?? 10000);
      formState.max_memory_bytes = Number(obj.max_memory_bytes ?? DEFAULT_MAX_MEMORY_BYTES);
      formState.max_body_size = Number(obj.max_body_size ?? 1048576);
      formState.cacheable_methods = Array.isArray(obj.cacheable_methods)
        ? obj.cacheable_methods.map(String)
        : ['GET'];
      formState.cacheable_status = Array.isArray(obj.cacheable_status)
        ? (obj.cacheable_status as (number | string)[])
        : [200];
      formState.vary_query = obj.vary_query !== false;
      formState.vary_headers = Array.isArray(obj.vary_headers)
        ? obj.vary_headers.map(String)
        : [];
    },
    toObject: () => {
      const statusNumbers = formState.cacheable_status
        .map((s) => Number(s))
        .filter((n) => !Number.isNaN(n) && n > 0);
      const varyHeaders = formState.vary_headers.map((h) => h.trim()).filter(Boolean);

      const obj: Record<string, unknown> = {
        default_ttl_secs: formState.default_ttl_secs,
        max_entries: formState.max_entries,
        max_memory_bytes: formState.max_memory_bytes || DEFAULT_MAX_MEMORY_BYTES,
        max_body_size: formState.max_body_size,
        cacheable_methods:
          formState.cacheable_methods.length > 0 ? formState.cacheable_methods : ['GET'],
        cacheable_status: statusNumbers.length > 0 ? statusNumbers : [200],
        vary_query: formState.vary_query,
      };
      if (varyHeaders.length > 0) {
        obj.vary_headers = varyHeaders;
      }
      return obj;
    },
  }
);

const handleStatusChange = () => {
  syncFormToYaml();
};
</script>
