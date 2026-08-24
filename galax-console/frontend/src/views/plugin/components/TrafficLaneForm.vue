<template>
  <div>
    <a-form-item label="实例元数据标签 Key (Meta Key)" required tooltip="上游服务实例注册信息 metadata 中的泳道标签属性名（默认 lane）">
      <a-input
        v-model:value="formState.meta_key"
        placeholder="lane"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="默认泳道 (Default Lane)" tooltip="当请求未命中任何规则时的兜底目标泳道；若留空则默认回退到无标签的基线节点 (baseline)">
      <a-input
        v-model:value="formState.default_lane"
        placeholder="例如 baseline 或 staging (可为空)"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="自动注入染色透传请求头" tooltip="开启后自动向向下游请求中注入 x-traffic-lane 与 W3C Baggage 标准头">
      <a-switch
        v-model:checked="formState.inject_headers"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="无匹配实例时自动降级" tooltip="当整个级联泳道候选链均无可用物理节点时，是否自动降级回退到全量健康实例；关闭则直接返回 503 拒绝">
      <a-switch
        v-model:checked="formState.auto_fallback"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <!-- 泳道染色规则列表 -->
    <a-divider orientation="left">入口染色规则列表 (按优先级升序评估)</a-divider>
    
    <div v-for="(rule, idx) in formState.rules" :key="idx" style="margin-bottom: 16px; padding: 12px; border: 1px dashed #d9d9d9; border-radius: 4px; position: relative;">
      <a-button
        type="link"
        danger
        size="small"
        style="position: absolute; right: 8px; top: 8px;"
        @click="removeRule(idx)"
      >
        删除规则
      </a-button>

      <a-row :gutter="16">
        <a-col :span="12">
          <a-form-item label="规则描述" style="margin-bottom: 8px">
            <a-input v-model:value="rule.name" placeholder="例如 VIP用户灰度" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="目标泳道 (Target Lane)" required style="margin-bottom: 8px">
            <a-input v-model:value="rule.target_lane" placeholder="例如 dev-feature-a" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-row :gutter="16">
        <a-col :span="12">
          <a-form-item label="优先级 (Order)" style="margin-bottom: 8px">
            <a-input-number v-model:value="rule.order" style="width: 100%" placeholder="越小越优先" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="流量百分比切分 (1~100)" style="margin-bottom: 8px">
            <a-input-number v-model:value="rule.percentage" :min="1" :max="100" style="width: 100%" placeholder="100 表示全量" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <a-button type="dashed" block @click="addRule" style="margin-bottom: 16px">
      + 添加染色匹配规则
    </a-button>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface FormRule {
  name: string;
  target_lane: string;
  order: number;
  percentage?: number;
}

const formState = reactive<{
  meta_key: string;
  default_lane: string;
  inject_headers: boolean;
  auto_fallback: boolean;
  rules: FormRule[];
}>({
  meta_key: 'lane',
  default_lane: '',
  inject_headers: true,
  auto_fallback: true,
  rules: [],
});

const addRule = () => {
  formState.rules.push({
    name: `规则 ${formState.rules.length + 1}`,
    target_lane: '',
    order: formState.rules.length * 10,
    percentage: 100,
  });
  syncFormToYaml();
};

const removeRule = (idx: number) => {
  formState.rules.splice(idx, 1);
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.meta_key = obj.meta_key ?? 'lane';
      formState.default_lane = obj.default_lane ?? '';
      formState.inject_headers = obj.inject_headers !== false;
      formState.auto_fallback = obj.auto_fallback !== false;
      formState.rules = Array.isArray(obj.rules) ? obj.rules : [];
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    meta_key: formState.meta_key || 'lane',
    inject_headers: formState.inject_headers,
    auto_fallback: formState.auto_fallback,
    rules: formState.rules.map((r) => {
      const item: any = {
        name: r.name || 'lane-rule',
        target_lane: r.target_lane,
        order: r.order ?? 0,
      };
      if (r.percentage && r.percentage < 100) {
        item.percentage = r.percentage;
      }
      return item;
    }),
  };

  if (formState.default_lane && formState.default_lane.trim() !== '') {
    obj.default_lane = formState.default_lane.trim();
  }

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
