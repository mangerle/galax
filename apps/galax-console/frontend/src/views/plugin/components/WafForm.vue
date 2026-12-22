<template>
  <div>
    <a-form-item label="启用的防护规则集" required tooltip="选择需要激活的 Web 攻击检测规则分组">
      <a-checkbox-group v-model:value="formState.rules" @change="syncFormToYaml" class="field-full">
        <a-row :gutter="[12, 10]">
          <a-col v-for="opt in ruleOptions" :key="opt.value" :span="24">
            <a-checkbox :value="opt.value">
              <span class="strong-text">{{ opt.label }}</span>
              <span class="form-hint">{{ opt.desc }}</span>
            </a-checkbox>
          </a-col>
        </a-row>
      </a-checkbox-group>
    </a-form-item>

    <a-form-item label="防护执行模式 (Mode)" tooltip="Block 模式下命中攻击立即短路拦截并返回错误码；Detect 模式仅记录 Warn 告警日志不拦截">
      <a-radio-group v-model:value="formState.mode" button-style="solid" @change="syncFormToYaml">
        <a-radio-button value="Block">拦截模式 (Block)</a-radio-button>
        <a-radio-button value="Detect">观察模式 (Detect)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <a-form-item v-if="formState.mode === 'Block'" label="拦截阻断 HTTP 状态码" tooltip="命中攻击被拦截时返回给客户端的 HTTP 状态码，默认 403 Forbidden">
      <a-input-number v-model:value="formState.reject_status" :min="200" :max="599" @change="syncFormToYaml" class="field-full"/>
    </a-form-item>

    <a-form-item label="是否扫描请求体 (Inspect Body)" tooltip="开启后将缓冲并扫描请求体中的攻击特征">
      <a-switch v-model:checked="formState.inspect_body" @change="syncFormToYaml"/>
    </a-form-item>

    <a-form-item v-if="formState.inspect_body" label="请求体扫描字节上限" tooltip="单次请求体最大扫描字节数，默认 64KB (65536 字节)">
      <a-input-number v-model:value="formState.body_limit" :min="1" @change="syncFormToYaml" class="field-full"/>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const ruleOptions = [
  { label: 'SQL 注入防护 (SqlInjection)', value: 'SqlInjection', desc: '词法检测与数据库系统表、高危函数、时间盲注、可执行注释等 CRS 来源规则' },
  { label: 'XSS 跨站脚本防护 (Xss)', value: 'Xss', desc: '检测 script 标签、事件处理器、危险协议、DOM 操作与可疑 JavaScript 调用' },
  { label: '路径穿越与敏感文件 (PathTraversal)', value: 'PathTraversal', desc: '检测目录穿越、系统敏感文件与 .git/.env 等受限文件访问' },
  { label: '系统命令注入防护 (CommandInjection)', value: 'CommandInjection', desc: '检测 Shell 表达式、Unix/Windows 命令、PowerShell 与 Shellshock 特征' },
  { label: '协议违规与走私防护 (ProtocolViolation)', value: 'ProtocolViolation', desc: '检测请求行注入、响应头注入、NUL/CRLF、GET/HEAD 请求体与重复 Content-Type' },
  { label: '安全扫描器识别 (ScannerDetection)', value: 'ScannerDetection', desc: '根据 User-Agent 识别 sqlmap、nikto、nuclei、masscan 等常见扫描工具' },
  { label: 'PHP 注入防护 (PhpInjection)', value: 'PhpInjection', desc: '检测 PHP 开放标签、php:// 流、高危 PHP 函数与危险包装器协议' },
  { label: '通用注入/SSRF/SSTI (GenericInjection)', value: 'GenericInjection', desc: '检测 Node.js 敏感对象、云元数据 SSRF 地址、原型污染与服务端模板注入' },
  { label: 'Java 注入防护 (JavaInjection)', value: 'JavaInjection', desc: '检测 JNDI/Log4Shell 载荷与 java.lang.Runtime/ProcessBuilder 访问' },
];

const DEFAULT_RULES = [
  'SqlInjection',
  'Xss',
  'PathTraversal',
  'CommandInjection',
  'ProtocolViolation',
  'ScannerDetection',
  'PhpInjection',
  'GenericInjection',
  'JavaInjection',
];

const formState = reactive<{
  rules: string[];
  mode: string;
  reject_status: number;
  inspect_body: boolean;
  body_limit: number;
}>({
  rules: [...DEFAULT_RULES],
  mode: 'Block',
  reject_status: 403,
  inspect_body: true,
  body_limit: 65536,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['rules', 'mode', 'reject_status', 'inspect_body', 'body_limit'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.rules = Array.isArray(obj.rules) ? obj.rules.map(String) : [...DEFAULT_RULES];
      formState.mode = typeof obj.mode === 'string' && obj.mode ? obj.mode : 'Block';
      formState.reject_status = Number(obj.reject_status ?? 403);
      formState.inspect_body = obj.inspect_body !== false;
      formState.body_limit = Number(obj.body_limit ?? 65536);
    },
    toObject: () => ({
      rules: formState.rules.length > 0 ? formState.rules : [...DEFAULT_RULES],
      mode: formState.mode,
      reject_status: formState.reject_status,
      inspect_body: formState.inspect_body,
      body_limit: formState.body_limit,
    }),
  }
);
</script>
