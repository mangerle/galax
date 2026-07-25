<template>
  <div>
    <a-form-item label="实例 Metadata 匹配键名 (meta_key)">
      <a-input
        v-model:value="formState.meta_key"
        placeholder="例如: version (默认)"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="灰度目标节点属性值 (meta_value)">
      <a-input
        v-model:value="formState.meta_value"
        placeholder="例如: 2.0.0 或 canary"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="切入灰度节点的概率百分比 (%)">
      <div style="display: flex; align-items: center; gap: 16px">
        <a-slider
          v-model:value="formState.weight"
          :min="0"
          :max="100"
          :step="0.1"
          style="flex: 1"
          @change="syncFormToYaml"
        />
        <a-input-number
          v-model:value="formState.weight"
          :min="0"
          :max="100"
          :step="0.1"
          style="width: 90px"
          @change="syncFormToYaml"
        />
      </div>
    </a-form-item>

    <a-card size="small" style="margin-top: 16px; background-color: #fafafa">
      <div style="display: flex; justify-content: space-between; align-items: center">
        <div>
          <div style="font-weight: 600">目标节点全灭自动降级 (auto_fallback)</div>
          <div style="color: #8c8c8c; font-size: 12px; margin-top: 4px">
            当命中灰度分流但目标新节点全灭 (0 实例) 时，自动降级回退到基线主干节点，保障线上普通用户请求不受影响。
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
  meta_key: 'version',
  meta_value: '2.0.0',
  weight: 5.0,
  auto_fallback: true,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.meta_key = obj.meta_key ?? 'version';
      formState.meta_value = obj.meta_value ?? '2.0.0';
      formState.weight = typeof obj.weight === 'number' ? obj.weight : 5.0;
      formState.auto_fallback = obj.auto_fallback !== false;
    }
  } catch (e) {
    // 保持现状
  }
};

const syncFormToYaml = () => {
  const configObj = {
    meta_key: formState.meta_key || 'version',
    meta_value: formState.meta_value || '',
    weight: typeof formState.weight === 'number' ? formState.weight : 0.0,
    auto_fallback: formState.auto_fallback,
  };
  emit('update:modelValue', jsYaml.dump(configObj));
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
