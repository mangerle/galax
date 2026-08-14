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

    <div style="margin-bottom: 16px; display: flex; justify-content: space-between; align-items: center">
      <span style="font-weight: 600">字段级转换操作规则列表</span>
      <a-button type="dashed" size="small" @click="addOperation">
        <template #icon><PlusOutlined /></template> 添加操作规则
      </a-button>
    </div>

    <div v-if="operations.length === 0" style="text-align: center; color: rgba(0,0,0,0.45); margin: 24px 0">
      暂未配置任何转换操作规则，请点击上方按钮添加
    </div>

    <div
      v-for="(op, idx) in operations"
      :key="idx"
      style="border: 1px solid #f0f0f0; border-radius: 8px; padding: 12px; margin-bottom: 12px; background: #fafafa"
    >
      <div style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px">
        <span style="font-weight: 500">规则 #{{ idx + 1 }}</span>
        <a-button type="link" danger size="small" @click="removeOperation(idx)">
          <template #icon><DeleteOutlined /></template> 删除
        </a-button>
      </div>

      <a-row :gutter="12">
        <a-col :span="8">
          <a-form-item label="操作类型" style="margin-bottom: 8px">
            <a-select v-model:value="op.action" @change="syncFormToYaml">
              <a-select-option value="set">设置字段 (set)</a-select-option>
              <a-select-option value="remove">删除字段 (remove)</a-select-option>
              <a-select-option value="rename">重命名字段 (rename)</a-select-option>
              <a-select-option value="inject_header">注入Header值 (inject_header)</a-select-option>
            </a-select>
          </a-form-item>
        </a-col>

        <!-- set 模式 -->
        <template v-if="op.action === 'set'">
          <a-col :span="8">
            <a-form-item label="目标路径 (Path)" style="margin-bottom: 8px">
              <a-input v-model:value="op.path" placeholder="$.source" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
          <a-col :span="8">
            <a-form-item label="设定值 (Value/JSON)" style="margin-bottom: 8px">
              <a-input v-model:value="op.valueStr" placeholder="固定文本或JSON值" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
        </template>

        <!-- remove 模式 -->
        <template v-else-if="op.action === 'remove'">
          <a-col :span="16">
            <a-form-item label="待删除字段路径 (Path)" style="margin-bottom: 8px">
              <a-input v-model:value="op.path" placeholder="$.user.password_hash" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
        </template>

        <!-- rename 模式 -->
        <template v-else-if="op.action === 'rename'">
          <a-col :span="8">
            <a-form-item label="原始路径 (From)" style="margin-bottom: 8px">
              <a-input v-model:value="op.from" placeholder="old_name" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
          <a-col :span="8">
            <a-form-item label="新路径 (To)" style="margin-bottom: 8px">
              <a-input v-model:value="op.to" placeholder="new_name" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
        </template>

        <!-- inject_header 模式 -->
        <template v-else-if="op.action === 'inject_header'">
          <a-col :span="8">
            <a-form-item label="来源响应头 (Header)" style="margin-bottom: 8px">
              <a-input v-model:value="op.header" placeholder="X-Trace-Id" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
          <a-col :span="8">
            <a-form-item label="注入目标路径 (Path)" style="margin-bottom: 8px">
              <a-input v-model:value="op.path" placeholder="$.trace_id" @change="syncFormToYaml" />
            </a-form-item>
          </a-col>
        </template>
      </a-row>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { ref, watch } from 'vue';
import { PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface UiOperation {
  action: 'set' | 'remove' | 'rename' | 'inject_header';
  path?: string;
  valueStr?: string;
  from?: string;
  to?: string;
  header?: string;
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
        operations.value = obj.operations.map((op: any) => {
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
            header: op.header ?? '',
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
    } else if (op.action === 'inject_header') {
      return {
        action: 'inject_header',
        header: op.header || 'X-Header',
        path: op.path || '$.field',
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
