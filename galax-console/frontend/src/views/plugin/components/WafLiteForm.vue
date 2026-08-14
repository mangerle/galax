<template>
  <div>
    <a-form-item label="启用的防护规则集" required tooltip="选择需要激活的 Web 攻击检测规则">
      <a-checkbox-group
        v-model:value="formState.rules"
        :options="ruleOptions"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="防护执行模式 (Mode)" tooltip="Block 模式下命中攻击立即短路拦截并返回错误码；Detect 模式仅记录 Warn 告警日志不拦截">
      <a-radio-group
        v-model:value="formState.mode"
        button-style="solid"
        @change="syncFormToYaml"
      >
        <a-radio-button value="Block">拦截模式 (Block)</a-radio-button>
        <a-radio-button value="Detect">观察模式 (Detect)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <a-form-item v-if="formState.mode === 'Block'" label="拦截阻断 HTTP 状态码" tooltip="命中攻击被拦截时返回给客户端的 HTTP 状态码，默认 403 Forbidden">
      <a-input-number
        v-model:value="formState.reject_status"
        :min="200"
        :max="599"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="是否深度扫描请求体 (Inspect Body)" tooltip="开启后将缓冲并扫描文本类请求体中的攻击特征">
      <a-switch
        v-model:checked="formState.inspect_body"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item v-if="formState.inspect_body" label="请求体扫描字节上限" tooltip="单次请求体最大扫描字节数，默认 64KB (65536 字节)">
      <a-input-number
        v-model:value="formState.body_limit"
        :min="1"
        style="width: 100%"
        @change="syncFormToYaml"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const ruleOptions = [
  { label: 'SQL 注入防护 (SqlInjection)', value: 'SqlInjection' },
  { label: 'XSS 跨站脚本防护 (Xss)', value: 'Xss' },
  { label: '路径穿越防护 (PathTraversal)', value: 'PathTraversal' },
  { label: '系统命令注入防护 (CommandInjection)', value: 'CommandInjection' },
  { label: '协议走私/违规防护 (ProtocolViolation)', value: 'ProtocolViolation' },
];

const formState = reactive<{
  rules: string[];
  mode: string;
  reject_status: number;
  inspect_body: boolean;
  body_limit: number;
}>({
  rules: ['SqlInjection', 'Xss', 'PathTraversal', 'CommandInjection', 'ProtocolViolation'],
  mode: 'Block',
  reject_status: 403,
  inspect_body: false,
  body_limit: 65536,
});

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      formState.rules = Array.isArray(obj.rules)
        ? obj.rules
        : ['SqlInjection', 'Xss', 'PathTraversal', 'CommandInjection', 'ProtocolViolation'];
      formState.mode = obj.mode ?? 'Block';
      formState.reject_status = obj.reject_status ?? 403;
      formState.inspect_body = obj.inspect_body ?? false;
      formState.body_limit = obj.body_limit ?? 65536;
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const obj: Record<string, any> = {
    rules: formState.rules.length > 0 ? formState.rules : ['SqlInjection'],
    mode: formState.mode,
    reject_status: formState.reject_status,
    inspect_body: formState.inspect_body,
    body_limit: formState.body_limit,
  };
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
