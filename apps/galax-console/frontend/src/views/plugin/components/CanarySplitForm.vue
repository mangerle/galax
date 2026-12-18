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
      <div class="slider-row">
        <Slider
          v-model:value="formState.weight"
          class="slider-input"
          :min="0"
          :max="100"
          :step="0.1"
          @change="syncFormToYaml"
        />
        <a-input-number
          v-model:value="formState.weight"
          class="slider-number"
          :min="0"
          :max="100"
          :step="0.1"
          @change="syncFormToYaml"
        />
      </div>
    </a-form-item>

    <div class="rule-card">
      <div class="rule-card-header">
        <div>
          <div class="rule-card-title switch-title">目标节点全灭自动降级 (auto_fallback)</div>
          <div class="switch-desc">
            当命中灰度分流但目标新节点全灭 (0 实例) 时，自动降级回退到基线主干节点，保障线上普通用户请求不受影响。
          </div>
        </div>
        <a-switch v-model:checked="formState.auto_fallback" @change="syncFormToYaml" />
      </div>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { Slider } from 'ant-design-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  meta_key: 'version',
  meta_value: '2.0.0',
  weight: 5.0,
  auto_fallback: true,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['meta_key', 'meta_value', 'weight', 'auto_fallback'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.meta_key =
        typeof obj.meta_key === 'string' && obj.meta_key ? obj.meta_key : 'version';
      formState.meta_value = typeof obj.meta_value === 'string' ? obj.meta_value : '2.0.0';
      formState.weight = typeof obj.weight === 'number' ? obj.weight : 5.0;
      formState.auto_fallback = obj.auto_fallback !== false;
    },
    toObject: () => ({
      meta_key: formState.meta_key || 'version',
      meta_value: formState.meta_value || '',
      weight: typeof formState.weight === 'number' ? formState.weight : 0.0,
      auto_fallback: formState.auto_fallback,
    }),
  }
);
</script>

<style scoped>
.slider-row {
  display: flex;
  align-items: center;
  gap: var(--space-4);
}

.slider-input {
  flex: 1;
  min-width: 0;
}

.slider-number {
  flex: none;
  width: 90px;
}

.switch-title {
  color: var(--color-text-heading);
}

.switch-desc {
  margin-top: var(--space-1);
  font-size: var(--font-size-xs);
  line-height: 1.6;
  color: var(--color-text-tertiary);
}
</style>
