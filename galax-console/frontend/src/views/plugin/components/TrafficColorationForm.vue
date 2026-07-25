<template>
  <div>
    <a-form-item label="染色 Header 键名 (color_header)">
      <a-input
        v-model:value="formState.color_header"
        placeholder="例如: X-Canary-Tag (默认)"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="实例 Metadata 匹配键名 (meta_key)">
      <a-input
        v-model:value="formState.meta_key"
        placeholder="例如: color (默认)"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-card size="small" style="margin-top: 16px; background-color: #fafafa">
      <div style="display: flex; justify-content: space-between; align-items: center">
        <div>
          <div style="font-weight: 600">自动降级回退主干节点 (auto_fallback)</div>
          <div style="color: #8c8c8c; font-size: 12px; margin-top: 4px">
            当泳道中未匹配到对应的染色节点时，自动降级回退到基线主干节点，保证全链路连通性。
          </div>
        </div>
        <a-switch v-model:checked="formState.auto_fallback" @change="syncFormToYaml" />
      </div>
    </a-card>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  color_header: 'X-Canary-Tag',
  meta_key: 'color',
  auto_fallback: true,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.color_header = obj.color_header ?? 'X-Canary-Tag';
      formState.meta_key = obj.meta_key ?? 'color';
      formState.auto_fallback = obj.auto_fallback !== false;
    }
  } catch (e) {
    // 解析错误不重置
  }
};

const syncFormToYaml = () => {
  const configObj = {
    color_header: formState.color_header || 'X-Canary-Tag',
    meta_key: formState.meta_key || 'color',
    auto_fallback: formState.auto_fallback,
  };
  emit('update:modelValue', jsYaml.dump(configObj));
};

watch(
  () => props.modelValue,
  (val) => {
    syncYamlToForm(val);
  },
  { immediate: true }
);
</script>
