<template>
  <div>
    <a-form-item label="允许解压的压缩算法" required tooltip="客户端通过 Content-Encoding 请求头声明的合法压缩算法列表">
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


    <a-form-item label="解压后请求体最大大小 (单位: 字节)" tooltip="解压后体积极限，超过该大小将立即拒绝（返回 413 Payload Too Large），防止 Zip Bomb 炸弹攻击（默认 10MB）">
      <a-input-number
        v-model:value="formState.max_decompressed_size"
        :min="1024"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="最大允许解压膨胀倍数 (Ratio)" tooltip="解压后体积 / 压缩前体积的比值上限（例如 100 表示最多允许膨胀 100 倍），超过直接拒绝（默认 100）">
      <a-input-number
        v-model:value="formState.max_decompression_ratio"
        :min="1"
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

const algorithmOptions = [
  { label: 'Gzip', value: 'Gzip', desc: '支持解压 Content-Encoding: gzip 格式请求体' },
  { label: 'Brotli (br)', value: 'Brotli', desc: '支持解压 Content-Encoding: br 格式请求体' },
  { label: 'Zstandard (zstd)', value: 'Zstd', desc: '支持解压 Content-Encoding: zstd 格式请求体' },
];


const formState = reactive<{
  algorithms: string[];
  max_decompressed_size: number;
  max_decompression_ratio: number;
}>({
  algorithms: ['Gzip', 'Brotli', 'Zstd'],
  max_decompressed_size: 10485760,
  max_decompression_ratio: 100,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.algorithms = Array.isArray(obj.algorithms) && obj.algorithms.length > 0
        ? obj.algorithms
        : ['Gzip', 'Brotli', 'Zstd'];
      formState.max_decompressed_size = obj.max_decompressed_size ?? 10485760;
      formState.max_decompression_ratio = obj.max_decompression_ratio ?? 100;
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    algorithms: formState.algorithms.length > 0 ? formState.algorithms : ['Gzip', 'Brotli', 'Zstd'],
    max_decompressed_size: formState.max_decompressed_size || 10485760,
    max_decompression_ratio: formState.max_decompression_ratio || 100,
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
