<template>
  <div>
    <div style="font-weight: bold; margin-bottom: 12px">Header 统一修饰规则列表：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="6">作用对象</a-col>
        <a-col :span="6">操作类型</a-col>
        <a-col :span="5">Header 键</a-col>
        <a-col :span="5">Header 值</a-col>
        <a-col :span="2" style="text-align: center">操作</a-col>
      </a-row>
      <div v-if="formState.rules.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(rule, index) in formState.rules" :key="index" class="factor-row" :gutter="8">
        <a-col :span="6">
          <a-select v-model:value="rule.target" style="width: 100%" @change="syncFormToYaml">
            <a-select-option value="request">请求头</a-select-option>
            <a-select-option value="response">响应头</a-select-option>
          </a-select>
        </a-col>
        <a-col :span="6">
          <a-select v-model:value="rule.action" style="width: 100%" @change="syncFormToYaml">
            <a-select-option value="add">追加</a-select-option>
            <a-select-option value="set">设置</a-select-option>
            <a-select-option value="remove">删除</a-select-option>
          </a-select>
        </a-col>
        <a-col :span="5">
          <a-input v-model:value="rule.name" placeholder="键名" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="5">
          <a-input v-model:value="rule.value" placeholder="值 (Remove时无效)" :disabled="rule.action === 'remove'" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="2" style="text-align: center">
          <a-button type="link" danger @click="removeHeaderRule(index)" style="padding: 0">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <div style="margin-top: 8px">
      <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="addHeaderRule"
          >
            <template #icon><PlusOutlined /></template>
            添加修饰规则
          </a-button>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// Header 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface HeaderRuleItem {
  action: string;
  target: string;
  name: string;
  value?: string;
}

const formState = reactive({
  rules: [] as HeaderRuleItem[],
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['rules'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.rules = Array.isArray(obj.rules)
        ? obj.rules
            .filter((r): r is Record<string, unknown> => Boolean(r) && typeof r === 'object')
            .map((r) => ({
              action: typeof r.action === 'string' && r.action ? r.action : 'add',
              target: typeof r.target === 'string' && r.target ? r.target : 'request',
              name: typeof r.name === 'string' ? r.name : '',
              value: r.value !== undefined ? String(r.value) : undefined,
            }))
        : [];
    },
    toObject: () => ({
      rules: formState.rules.map((rule) => {
        const item: Record<string, unknown> = {
          action: rule.action,
          target: rule.target,
          name: rule.name.trim(),
        };
        if (rule.action !== 'remove' && rule.value !== undefined) {
          item.value = rule.value;
        }
        return item;
      }),
    }),
  }
);

const addHeaderRule = () => {
  formState.rules.push({ action: 'add', target: 'request', name: '', value: '' });
  syncFormToYaml();
};

const removeHeaderRule = (index: number) => {
  formState.rules.splice(index, 1);
  syncFormToYaml();
};
</script>

<style scoped>
.factor-table {
  border: 1px solid var(--color-border);
  border-radius: 4px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: var(--color-bg-subtle);
  padding: 8px 12px;
  font-weight: bold;
  border-bottom: 1px solid var(--color-border-strong);
  font-size: 13px;
  color: rgba(0, 0, 0, 0.85);
}

.factor-row {
  padding: 8px 12px;
  border-bottom: 1px solid var(--color-border);
  align-items: center;
}

.factor-row:last-child {
  border-bottom: none;
}

.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: var(--color-bg-container);
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}


</style>
