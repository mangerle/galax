<template>
  <div>
    <a-form-item label="请求体大小限制上限 (单位: 字节)" tooltip="超过该大小的请求体将返回 413 并拒绝请求，默认 2MB (2097152 字节)">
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
      <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="addOperation"
          >
            <template #icon><PlusOutlined /></template>
            添加转换规则
          </a-button>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { ref } from 'vue';
import { Empty } from 'ant-design-vue';
import { PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface UiOperation {
  action: 'set' | 'remove' | 'rename';
  path?: string;
  valueStr?: string;
  from?: string;
  to?: string;
}

const maxBodySize = ref(2097152);
const operations = ref<UiOperation[]>([]);

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['operations', 'max_body_size'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) {
        if (operations.value.length === 0) {
          operations.value = [{ action: 'set', path: '$.metadata.gateway', valueStr: 'Galax' }];
        }
        return;
      }
      maxBodySize.value = Number(obj.max_body_size ?? 2097152);
      if (Array.isArray(obj.operations)) {
        operations.value = obj.operations
          .filter(
            (op): op is Record<string, unknown> =>
              Boolean(op) &&
              typeof op === 'object' &&
              (op.action === 'set' || op.action === 'remove' || op.action === 'rename')
          )
          .map((op) => {
            let valueStr = '';
            if (op.value !== undefined) {
              valueStr = typeof op.value === 'string' ? op.value : JSON.stringify(op.value);
            }
            return {
              action: op.action as 'set' | 'remove' | 'rename',
              path: typeof op.path === 'string' ? op.path : '',
              valueStr,
              from: typeof op.from === 'string' ? op.from : '',
              to: typeof op.to === 'string' ? op.to : '',
            };
          });
      } else {
        operations.value = [];
      }
    },
    toObject: () => {
      const opsList = operations.value.map((op) => {
        if (op.action === 'set') {
          let val: unknown = op.valueStr ?? '';
          try {
            if (
              op.valueStr?.startsWith('{') ||
              op.valueStr?.startsWith('[') ||
              op.valueStr === 'true' ||
              op.valueStr === 'false'
            ) {
              val = JSON.parse(op.valueStr);
            }
          } catch {
            val = op.valueStr;
          }
          return {
            action: 'set',
            path: op.path || '$.field',
            value: val,
          };
        }
        if (op.action === 'remove') {
          return {
            action: 'remove',
            path: op.path || '$.field',
          };
        }
        return {
          action: 'rename',
          from: op.from || 'oldField',
          to: op.to || 'newField',
        };
      });

      return {
        operations: opsList,
        max_body_size: maxBodySize.value,
      };
    },
  }
);

const addOperation = () => {
  operations.value.push({
    action: 'set',
    path: '$.metadata.gateway',
    valueStr: 'Galax',
  });
  syncFormToYaml();
};

const removeOperation = (idx: number) => {
  operations.value.splice(idx, 1);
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
