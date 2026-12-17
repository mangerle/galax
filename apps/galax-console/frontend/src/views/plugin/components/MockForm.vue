<template>
  <div>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="响应状态码">
          <a-input-number v-model:value="formState.status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="Content-Type">
          <a-input v-model:value="formState.content_type" placeholder="例如: application/json" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-form-item label="响应体">
      <a-textarea v-model:value="formState.body" :rows="4" placeholder='例如: {"code":0,"msg":"ok"}' @change="syncFormToYaml" />
    </a-form-item>
    <div style="font-weight: bold; margin-bottom: 12px">额外响应头：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="10">Header 键</a-col>
        <a-col :span="11">Header 值</a-col>
        <a-col :span="3" style="text-align: center">操作</a-col>
      </a-row>
      <div v-if="formState.headers.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(item, index) in formState.headers" :key="index" class="factor-row" :gutter="8">
        <a-col :span="10">
          <a-input v-model:value="item.key" placeholder="例如: X-Mock" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="11">
          <a-input v-model:value="item.value" placeholder="例如: true" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="3" style="text-align: center">
          <a-button type="link" danger @click="removeMockHeader(index)" style="padding: 0">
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
            @click="addMockHeader"
          >
            <template #icon><PlusOutlined /></template>
            添加响应头
          </a-button>
    </div>
    <a-form-item label="响应延迟" style="margin-top: 16px">
      <a-radio-group v-model:value="formState.delay_mode" button-style="solid" @change="syncFormToYaml" style="width: 100%">
        <a-radio-button value="none" style="width: 33.33%; text-align: center">不延迟</a-radio-button>
        <a-radio-button value="fixed" style="width: 33.33%; text-align: center">固定延迟</a-radio-button>
        <a-radio-button value="random" style="width: 33.34%; text-align: center">随机延迟</a-radio-button>
      </a-radio-group>
    </a-form-item>
    <a-form-item v-if="formState.delay_mode === 'fixed'" label="延迟时间 (毫秒)">
      <a-input-number v-model:value="formState.delay_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <div v-else-if="formState.delay_mode === 'random'">
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="最小延迟 (毫秒)">
            <a-input-number v-model:value="formState.delay_min_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="最大延迟 (毫秒)">
            <a-input-number v-model:value="formState.delay_max_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

// Mock 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  status: 200,
  body: '{"code":0,"msg":"ok"}',
  content_type: 'application/json',
  headers: [] as { key: string; value: string }[],
  delay_mode: 'none' as 'none' | 'fixed' | 'random',
  delay_ms: 0,
  delay_min_ms: 0,
  delay_max_ms: 0,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['status', 'body', 'content_type', 'headers', 'delay'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.status = Number(obj.status ?? 200);
      formState.body = typeof obj.body === 'string' ? obj.body : '';
      formState.content_type =
        typeof obj.content_type === 'string' && obj.content_type
          ? obj.content_type
          : 'application/json';
      const rawHeaders =
        obj.headers && typeof obj.headers === 'object' && !Array.isArray(obj.headers)
          ? (obj.headers as Record<string, unknown>)
          : {};
      formState.headers = Object.entries(rawHeaders).map(([k, v]) => ({
        key: k,
        value: String(v ?? ''),
      }));
      const delay =
        obj.delay && typeof obj.delay === 'object' && !Array.isArray(obj.delay)
          ? (obj.delay as Record<string, unknown>)
          : null;
      if (!delay) {
        formState.delay_mode = 'none';
      } else if (delay.mode === 'fixed') {
        formState.delay_mode = 'fixed';
        formState.delay_ms = Number(delay.ms ?? 0);
      } else if (delay.mode === 'random') {
        formState.delay_mode = 'random';
        formState.delay_min_ms = Number(delay.min_ms ?? 0);
        formState.delay_max_ms = Number(delay.max_ms ?? 0);
      } else {
        formState.delay_mode = 'none';
      }
    },
    toObject: () => {
      const obj: Record<string, unknown> = {
        status: formState.status,
        body: formState.body,
        content_type: formState.content_type,
      };
      const headersMap: Record<string, string> = {};
      formState.headers.forEach((item) => {
        if (item.key.trim()) {
          headersMap[item.key.trim()] = item.value;
        }
      });
      if (Object.keys(headersMap).length > 0) {
        obj.headers = headersMap;
      }
      if (formState.delay_mode === 'fixed') {
        obj.delay = { mode: 'fixed', ms: formState.delay_ms };
      } else if (formState.delay_mode === 'random') {
        obj.delay = {
          mode: 'random',
          min_ms: formState.delay_min_ms,
          max_ms: formState.delay_max_ms,
        };
      }
      return obj;
    },
  }
);

const addMockHeader = () => {
  formState.headers.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeMockHeader = (index: number) => {
  formState.headers.splice(index, 1);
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
