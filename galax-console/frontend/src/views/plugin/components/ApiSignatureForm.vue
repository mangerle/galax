<template>
  <div>
    <a-form-item label="允许的时钟偏差 (单位: 秒)">
      <a-input-number v-model:value="formState.clock_skew_seconds" :min="0" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <div style="font-weight: bold; margin-bottom: 12px">App Key 与 Secret 映射：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="10">App Key</a-col>
        <a-col :span="11">Secret</a-col>
        <a-col :span="3" style="text-align: center">操作</a-col>
      </a-row>
      <div v-if="formState.app_secrets.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(item, index) in formState.app_secrets" :key="index" class="factor-row" :gutter="8">
        <a-col :span="10">
          <a-input v-model:value="item.key" placeholder="例如: my_app_key" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="11">
          <a-input v-model:value="item.value" placeholder="例如: my_app_secret" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="3" style="text-align: center">
          <a-button type="link" danger @click="removeAppSecretItem(index)" style="padding: 0">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <div style="margin-top: 8px">
      <span class="add-param-btn" @click="addAppSecretItem">
        <PlusOutlined style="margin-right: 4px" />添加秘钥项
      </span>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import * as jsYaml from 'js-yaml';

// ApiSignature 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  clock_skew_seconds: 300,
  app_secrets: [] as { key: string; value: string }[]
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.clock_skew_seconds = obj?.clock_skew_seconds ?? 300;
    formState.app_secrets = Object.entries(obj?.app_secrets || {}).map(([k, v]) => ({ key: k, value: String(v) }));
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

const syncFormToYaml = () => {
  const secretsMap: Record<string, string> = {};
  formState.app_secrets.forEach(item => {
    if (item.key.trim()) {
      secretsMap[item.key.trim()] = item.value;
    }
  });
  emit('update:modelValue', jsYaml.dump({
    clock_skew_seconds: formState.clock_skew_seconds,
    app_secrets: secretsMap
  }));
};

// 外部 YAML 变化同步到表单;空配置则回填默认 YAML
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

const addAppSecretItem = () => {
  formState.app_secrets.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeAppSecretItem = (index: number) => {
  formState.app_secrets.splice(index, 1);
  syncFormToYaml();
};
</script>

<style scoped>
.factor-table {
  border: 1px solid #f0f0f0;
  border-radius: 4px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: #fafafa;
  padding: 8px 12px;
  font-weight: bold;
  border-bottom: 1px solid #e8e8e8;
  font-size: 13px;
  color: rgba(0, 0, 0, 0.85);
}

.factor-row {
  padding: 8px 12px;
  border-bottom: 1px solid #f0f0f0;
  align-items: center;
}

.factor-row:last-child {
  border-bottom: none;
}

.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: #fff;
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}

.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  user-select: none;
}

.add-param-btn:hover {
  color: #40a9ff;
}
</style>
