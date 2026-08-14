<template>
  <div>
    <a-form-item label="启用的压缩算法与优先级" required tooltip="按选择顺序决定算法匹配优先级 (例如优先选用更高压缩比的 Brotli 或 Zstd)">
      <a-checkbox-group
        v-model:value="formState.algorithms"
        style="width: 100%"
        @change="syncFormToYaml"
      >
        <a-row :gutter="[12, 10]">
          <a-col v-for="opt in algorithmOptions" :key="opt.value" :span="24">
            <a-checkbox :value="opt.value">
              <span style="font-weight: 500">{{ opt.label }}</span>
              <span style="color: rgba(0,0,0,0.45); margin-left: 8px; font-size: 12px">{{ opt.desc }}</span>
            </a-checkbox>
          </a-col>
        </a-row>
      </a-checkbox-group>
    </a-form-item>


    <a-form-item label="最小压缩阈值 (单位: 字节)" tooltip="响应体小于该大小不进行压缩，避免小报文压缩反而增大体积（默认 1024 字节）">
      <a-input-number
        v-model:value="formState.min_length"
        :min="0"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="压缩级别 (Compression Level)" tooltip="压缩质量与 CPU 开销的权衡（Gzip: 1-9, Brotli: 1-11, 默认 6）">
      <a-input-number
        v-model:value="formState.level"
        :min="1"
        :max="11"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="可压缩 Content-Type 前缀列表" tooltip="仅对匹配前缀的响应体执行动态压缩">
      <a-select
        v-model:value="formState.content_types"
        mode="tags"
        placeholder="请输入 Content-Type，例如 text/, application/json"
        style="width: 100%"
        @change="handleTypesChange"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const algorithmOptions = [
  { label: 'Brotli (br)', value: 'Brotli', desc: 'Google 开发的高效压缩算法，文本压缩比最高，现代浏览器普遍支持' },
  { label: 'Zstandard (zstd)', value: 'Zstd', desc: 'Facebook 开发的新一代超高速压缩算法，兼顾极高吞吐与高压缩比' },
  { label: 'Gzip', value: 'Gzip', desc: '最经典、通用兼容性最广的压缩标准算法' },
];


const defaultTypes = [
  'text/',
  'application/json',
  'application/xml',
  'application/javascript',
  'application/wasm',
  'image/svg+xml',
];

const formState = reactive<{
  algorithms: string[];
  min_length: number;
  level: number;
  content_types: string[];
}>({
  algorithms: ['Brotli', 'Zstd', 'Gzip'],
  min_length: 1024,
  level: 6,
  content_types: [...defaultTypes],
});

const handleTypesChange = () => {
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.algorithms = Array.isArray(obj.algorithms) && obj.algorithms.length > 0
        ? obj.algorithms
        : ['Brotli', 'Zstd', 'Gzip'];
      formState.min_length = obj.min_length ?? 1024;
      formState.level = obj.level ?? 6;
      formState.content_types = Array.isArray(obj.content_types) && obj.content_types.length > 0
        ? obj.content_types
        : [...defaultTypes];
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    algorithms: formState.algorithms.length > 0 ? formState.algorithms : ['Brotli', 'Gzip'],
    min_length: formState.min_length,
    level: formState.level,
    content_types: formState.content_types.length > 0 ? formState.content_types : defaultTypes,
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
