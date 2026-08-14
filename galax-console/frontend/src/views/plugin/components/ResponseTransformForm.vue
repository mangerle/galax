<template>
  <div>
    <a-form-item label="触发转换的状态码列表" tooltip="仅针对匹配该状态码列表的响应体执行转换（默认 200）">
      <a-select
        v-model:value="statusCodes"
        mode="tags"
        placeholder="例如 200, 201"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="响应体大小限制上限 (单位: 字节)" tooltip="超过该大小的响应体将跳过转换直接透传，默认 2MB (2097152 字节)">
      <a-input-number
        v-model:value="maxBodySize"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <div style="font-weight: bold; margin-bottom: 12px">字段级转换操作规则列表：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="6">操作类型</a-col>
        <a-col :span="8">字段路径</a-col>
        <a-col :span="8">设定值 / 新路径</a-col>
        <a-col :span="2" style="text-align: center">操作</a-col>
      </a-row>

      <div v-if="operations.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>

      <a-row
        v-else
        v-for="(op, idx) in operations"
        :key="idx"
        class="factor-row"
        :gutter="8"
      >
        <a-col :span="6">
          <a-select v-model:value="op.action" style="width: 100%" @change="syncFormToYaml">
            <a-select-option value="set">设置</a-select-option>
            <a-select-option value="remove">删除</a-select-option>
            <a-select-option value="rename">重命名</a-select-option>
          </a-select>
        </a-col>

        <a-col :span="8">
          <a-input
            v-if="op.action === 'rename'"
            v-model:value="op.from"
            placeholder="原始路径"
            @change="syncFormToYaml"
          />
          <a-input
            v-else
            v-model:value="op.path"
            placeholder="字段路径 (例如 $.name)"
            @change="syncFormToYaml"
          />
        </a-col>

        <a-col :span="8">
          <a-input
            v-if="op.action === 'set'"
            v-model:value="op.valueStr"
            placeholder="设定值 (文本/JSON)"
            @change="syncFormToYaml"
          />
          <a-input
            v-else-if="op.action === 'rename'"
            v-model:value="op.to"
            placeholder="新路径"
            @change="syncFormToYaml"
          />
          <a-input
            v-else
            placeholder="无需设值"
            disabled
          />
        </a-col>

        <a-col :span="2" style="text-align: center">
          <a-button type="link" danger @click="removeOperation(idx)" style="padding: 0">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>

    <div style="margin-top: 8px">
      <span class="add-param-btn" @click="addOperation">
        <PlusOutlined style="margin-right: 4px" />添加转换规则
      </span>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { ref, watch } from 'vue';
import { Empty } from 'ant-design-vue';
import { PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface UiOperation {
  action: 'set' | 'remove' | 'rename';
  path?: string;
  valueStr?: string;
  from?: string;
  to?: string;
}

const statusCodes = ref<(number | string)[]>([200]);
const maxBodySize = ref(2097152);
const operations = ref<UiOperation[]>([]);

const addOperation = () => {
  operations.value.push({
    action: 'remove',
    path: '$.user.password_hash',
  });
  syncFormToYaml();
};

const removeOperation = (idx: number) => {
  operations.value.splice(idx, 1);
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      statusCodes.value = Array.isArray(obj.status_codes) ? obj.status_codes : [200];
      maxBodySize.value = obj.max_body_size ?? 2097152;
      if (Array.isArray(obj.operations)) {
        operations.value = obj.operations
          .filter((op: any) => op.action === 'set' || op.action === 'remove' || op.action === 'rename')
          .map((op: any) => {
            let valueStr = '';
            if (op.value !== undefined) {
              valueStr = typeof op.value === 'string' ? op.value : JSON.stringify(op.value);
            }
            return {
              action: op.action ?? 'remove',
              path: op.path ?? '',
              valueStr,
              from: op.from ?? '',
              to: op.to ?? '',
            };
          });
      }
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const codes = statusCodes.value
    .map((s) => Number(s))
    .filter((n) => !isNaN(n) && n > 0);

  const opsList = operations.value.map((op) => {
    if (op.action === 'set') {
      let val: any = op.valueStr ?? '';
      try {
        if (op.valueStr?.startsWith('{') || op.valueStr?.startsWith('[') || op.valueStr === 'true' || op.valueStr === 'false') {
          val = JSON.parse(op.valueStr);
        }
      } catch (e) {
        val = op.valueStr;
      }
      return {
        action: 'set',
        path: op.path || '$.field',
        value: val,
      };
    } else if (op.action === 'remove') {
      return {
        action: 'remove',
        path: op.path || '$.field',
      };
    } else if (op.action === 'rename') {
      return {
        action: 'rename',
        from: op.from || 'oldField',
        to: op.to || 'newField',
      };
    }
    return { action: 'set', path: '$.field', value: '' };
  });

  const obj = {
    status_codes: codes.length > 0 ? codes : [200],
    operations: opsList,
    max_body_size: maxBodySize.value,
  };

  emit('update:modelValue', jsYaml.dump(obj));
};

watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      operations.value = [
        { action: 'remove', path: '$.user.password_hash' },
      ];
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);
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
