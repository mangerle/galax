<template>
  <div>
    <a-form-item label="触发转换的状态码列表" tooltip="仅针对匹配该状态码列表的响应体执行转换（默认 200）">
      <a-select v-model:value="statusCodes" mode="tags" placeholder="例如 200, 201" @change="syncFormToYaml" class="field-full" />
    </a-form-item>

    <a-form-item label="响应体大小限制上限 (单位: 字节)" tooltip="超过该大小的响应体将跳过转换直接透传，默认 64KB (65536 字节)，最大 128KB (131072 字节)">
      <a-input-number v-model:value="maxBodySize" :min="1" :max="131072" @change="syncFormToYaml" class="field-full" />
    </a-form-item>

    <a-form-item label="转换失败容错策略 (Fail Strategy)" tooltip="解析、SM4 加解密或序列化失败时的处理策略：透传原始响应或阻断返回 500 防止敏感字段泄露">
      <a-select v-model:value="failStrategy" @change="syncFormToYaml" class="field-full">
        <a-select-option value="passthrough">passthrough (透传原始响应)</a-select-option>
        <a-select-option value="block500">block500 (阻断并返回 500)</a-select-option>
      </a-select>
    </a-form-item>

    <div class="form-section-title">字段级转换操作规则列表：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="5">操作类型</a-col>
        <a-col :span="6">字段路径</a-col>
        <a-col :span="11">设定值 / 新路径 / SM4 参数</a-col>
        <a-col :span="2" class="col-center">操作</a-col>
      </a-row>

      <div v-if="operations.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>

      <a-row v-else v-for="(op, idx) in operations" :key="idx" class="factor-row" :gutter="8">
        <a-col :span="5">
          <a-select v-model:value="op.action" @change="syncFormToYaml" class="field-full">
            <a-select-option value="set">设置</a-select-option>
            <a-select-option value="remove">删除</a-select-option>
            <a-select-option value="rename">重命名</a-select-option>
            <a-select-option value="sm4_encrypt">SM4 加密</a-select-option>
            <a-select-option value="sm4_decrypt">SM4 解密</a-select-option>
          </a-select>
        </a-col>

        <a-col :span="6">
          <a-input v-if="op.action === 'rename'" v-model:value="op.from" placeholder="原始路径" @change="syncFormToYaml" />
          <a-input v-else v-model:value="op.path" placeholder="字段路径 (例如 $.name)" @change="syncFormToYaml" />
        </a-col>

        <a-col :span="11">
          <a-input v-if="op.action === 'set'" v-model:value="op.valueStr" placeholder="设定值 (文本/JSON)" @change="syncFormToYaml" />
          <a-input v-else-if="op.action === 'rename'" v-model:value="op.to" placeholder="新路径" @change="syncFormToYaml" />
          <a-row v-else-if="op.action === 'sm4_encrypt' || op.action === 'sm4_decrypt'" :gutter="6">
            <a-col :span="7">
              <a-select v-model:value="op.mode" @change="syncFormToYaml" class="field-full">
                <a-select-option value="gcm">GCM</a-select-option>
                <a-select-option value="cbc">CBC</a-select-option>
              </a-select>
            </a-col>
            <a-col :span="17">
              <a-input-password v-model:value="op.key" placeholder="32 位 hex 或 16B Base64 密钥" @change="syncFormToYaml" />
            </a-col>
          </a-row>
          <a-input v-else placeholder="无需设值" disabled />
        </a-col>

        <a-col :span="2" class="col-center">
          <a-button type="link" danger @click="removeOperation(idx)" class="row-delete">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>

    <div>
      <a-button type="dashed" block class="add-rule-button" @click="addOperation">
        <template #icon><PlusOutlined /></template>
        添加转换规则
      </a-button>
    </div>

    <div class="form-section-title" style="margin-top: 16px;">Header 级国密 SM4 加解密规则 (sm4_headers)：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="6">Header 名称</a-col>
        <a-col :span="4">动作</a-col>
        <a-col :span="4">模式</a-col>
        <a-col :span="8">密钥 (32 位 hex / 16B Base64)</a-col>
        <a-col :span="2" class="col-center">操作</a-col>
      </a-row>
      <div v-if="sm4Headers.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(item, idx) in sm4Headers" :key="idx" class="factor-row" :gutter="8">
        <a-col :span="6">
          <a-input v-model:value="item.name" placeholder="例如 X-Sensitive" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="4">
          <a-select v-model:value="item.action" @change="syncFormToYaml" class="field-full">
            <a-select-option value="encrypt">加密</a-select-option>
            <a-select-option value="decrypt">解密</a-select-option>
          </a-select>
        </a-col>
        <a-col :span="4">
          <a-select v-model:value="item.mode" @change="syncFormToYaml" class="field-full">
            <a-select-option value="gcm">GCM</a-select-option>
            <a-select-option value="cbc">CBC</a-select-option>
          </a-select>
        </a-col>
        <a-col :span="8">
          <a-input-password v-model:value="item.key" placeholder="16 字节 SM4 密钥" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="2" class="col-center">
          <a-button type="link" danger @click="removeSm4Header(idx)" class="row-delete">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <div>
      <a-button type="dashed" block class="add-rule-button" @click="addSm4Header">
        <template #icon><PlusOutlined /></template>
        添加 SM4 Header 规则
      </a-button>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { ref } from 'vue';
import { Empty } from 'ant-design-vue';
import { PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';
import {
  decodeSm4Headers,
  decodeTransformOperations,
  encodeSm4Headers,
  encodeTransformOperations,
  type UiSm4HeaderOp,
  type UiTransformOperation,
} from './transformCodec';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const statusCodes = ref<(number | string)[]>([200]);
const maxBodySize = ref(65536);
const failStrategy = ref<'passthrough' | 'block500'>('passthrough');
const operations = ref<UiTransformOperation[]>([]);
const sm4Headers = ref<UiSm4HeaderOp[]>([]);

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['status_codes', 'operations', 'max_body_size', 'fail_strategy', 'sm4_headers'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) {
        if (operations.value.length === 0) {
          operations.value = [{ action: 'remove', path: '$.user.password_hash' }];
        }
        return;
      }
      statusCodes.value = Array.isArray(obj.status_codes)
        ? (obj.status_codes as (number | string)[])
        : [200];
      maxBodySize.value = Number(obj.max_body_size ?? 65536);
      failStrategy.value =
        obj.fail_strategy === 'block500' || obj.fail_strategy === 'block_500'
          ? 'block500'
          : 'passthrough';
      operations.value = decodeTransformOperations(obj.operations);
      sm4Headers.value = decodeSm4Headers(obj.sm4_headers);
    },
    toObject: () => {
      const codes = statusCodes.value
        .map((s) => Number(s))
        .filter((n) => !Number.isNaN(n) && n > 0);
      const out: Record<string, unknown> = {
        status_codes: codes.length > 0 ? codes : [200],
        operations: encodeTransformOperations(operations.value),
        max_body_size: maxBodySize.value,
        fail_strategy: failStrategy.value,
      };
      const encodedHeaders = encodeSm4Headers(sm4Headers.value);
      if (encodedHeaders.length > 0) {
        out.sm4_headers = encodedHeaders;
      }
      return out;
    },
  }
);

const addOperation = () => {
  operations.value.push({ action: 'remove', path: '$.user.password_hash', mode: 'gcm', key: '' });
  syncFormToYaml();
};

const removeOperation = (idx: number) => {
  operations.value.splice(idx, 1);
  syncFormToYaml();
};

const addSm4Header = () => {
  sm4Headers.value.push({ name: '', action: 'encrypt', mode: 'gcm', key: '' });
  syncFormToYaml();
};

const removeSm4Header = (idx: number) => {
  sm4Headers.value.splice(idx, 1);
  syncFormToYaml();
};
</script>
