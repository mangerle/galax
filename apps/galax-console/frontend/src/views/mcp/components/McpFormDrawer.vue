<template>
  <AppDrawer
    :title="mode === 'create' ? '添加 MCP 服务' : '编辑 MCP 服务'"
    size="md"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    :submit-text="mode === 'create' ? '创建' : '保存'"
    @close="emit('close')"
    @submit="handleFormSubmit"
  >
    <a-form
      ref="formRef"
      :model="formState"
      :rules="rules"
      layout="vertical"
      scroll-to-first-error
    >
      <a-form-item label="服务唯一 ID" name="name">
        <a-input
          v-model:value="formState.name"
          :disabled="mode === 'edit'"
          placeholder="请输入服务唯一 ID，例：petstore"
        />
      </a-form-item>

      <a-form-item label="启用" name="enabled">
        <a-switch v-model:checked="formState.enabled" />
      </a-form-item>

      <a-form-item label="描述" name="description">
        <a-textarea
          v-model:value="formState.description"
          placeholder="请输入服务描述"
          :rows="2"
        />
      </a-form-item>

      <a-form-item label="上游服务" name="upstream">
        <a-select
          v-model:value="formState.upstream"
          class="field-full"
          show-search
          placeholder="请选择网关内注册的后端微服务"
          :options="serviceOptions"
        />
      </a-form-item>

      <div class="form-section-box">
        <div class="form-section-box-title">OpenAPI 规范来源</div>
        <a-form-item label="来源类型" name="sourceType">
          <a-radio-group v-model:value="formState.sourceType">
            <a-radio
              v-if="isAdmin || formState.sourceType === 'local'"
              value="local"
              :disabled="!isAdmin"
            >
              本地文件
            </a-radio>
            <a-radio value="remote">远程 URL</a-radio>
            <a-radio value="inline">内联文本</a-radio>
          </a-radio-group>
        </a-form-item>

        <a-form-item
          v-if="formState.sourceType === 'local'"
          label="规范文件路径"
          name="localPath"
        >
          <a-input
            v-model:value="formState.localPath"
            placeholder="网关机器上的 OpenAPI 规范文件路径，例: /data/specs/petstore.json"
          />
        </a-form-item>

        <a-form-item
          v-else-if="formState.sourceType === 'inline'"
          label="OpenAPI 规范内容 (JSON/YAML)"
          name="inlineContent"
        >
          <a-textarea
            v-model:value="formState.inlineContent"
            class="mono-textarea"
            :rows="6"
            placeholder="直接贴入 OpenAPI JSON 或 YAML 文本"
          />
        </a-form-item>

        <template v-else>
          <a-form-item label="规范 URL" name="remoteUrl">
            <a-input
              v-model:value="formState.remoteUrl"
              placeholder="OpenAPI 规范的远程 URL，例: https://petstore.example.com/openapi.json"
            />
          </a-form-item>
          <a-form-item label="刷新间隔（秒）" name="refreshInterval">
            <a-input-number
              v-model:value="formState.refreshInterval"
              class="field-full"
              :min="0"
              placeholder="默认 0（禁用定时刷新）"
            />
          </a-form-item>
        </template>
      </div>

      <a-form-item
        label="自定义接入路径"
        name="basePath"
        tooltip="可选，覆盖全局 mcp.path_prefix/{id} 默认规则，须以 / 开头"
        :rules="[{ validator: validateBasePath }]"
      >
        <a-input
          v-model:value="formState.basePath"
          placeholder="可选，例如: /custom-mcp/petstore"
          allow-clear
        />
      </a-form-item>

      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item
            label="工具白名单 (include)"
            tooltip="仅暴露指定的 operationId，留空不限制"
          >
            <a-select
              v-model:value="formState.include"
              mode="tags"
              class="field-full"
              placeholder="输入 operationId 后回车"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item
            label="工具黑名单 (exclude)"
            tooltip="排除指定的 operationId"
          >
            <a-select
              v-model:value="formState.exclude"
              mode="tags"
              class="field-full"
              placeholder="输入 operationId 后回车"
            />
          </a-form-item>
        </a-col>
      </a-row>

      <a-divider orientation="left">工具级治理（RBAC / 限流 / 审计）</a-divider>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="10">
          <a-form-item label="角色请求头">
            <a-input v-model:value="formState.roleHeader" placeholder="默认 X-Mcp-Role" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="10">
          <a-form-item label="调用方请求头">
            <a-input v-model:value="formState.callerHeader" placeholder="默认 X-Mcp-Caller" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="4">
          <a-form-item label="审计日志">
            <a-switch v-model:checked="formState.auditEnabled" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item label="工具 RBAC 权限规则">
        <div v-for="(rule, idx) in formState.rbacRules" :key="`rbac-${idx}`" class="gov-row">
          <a-input
            v-model:value="rule.tool_pattern"
            placeholder="工具模式，如 delete_* 或 *"
            style="width: 42%"
          />
          <a-select
            v-model:value="rule.allowed_roles"
            mode="tags"
            placeholder="允许角色（回车添加）"
            style="flex: 1"
          />
          <a-button danger size="small" @click="formState.rbacRules.splice(idx, 1)">删除</a-button>
        </div>
        <a-button type="dashed" block size="small" @click="addRbacRule">+ 添加 RBAC 规则</a-button>
      </a-form-item>

      <a-form-item label="工具级限流规则（令牌桶）">
        <div v-for="(rule, idx) in formState.rateLimitRules" :key="`rl-${idx}`" class="gov-row">
          <a-input
            v-model:value="rule.tool_pattern"
            placeholder="工具模式，如 pay_*"
            style="width: 30%"
          />
          <a-input-number
            v-model:value="rule.capacity"
            :min="1"
            placeholder="容量"
            style="width: 18%"
          />
          <a-input-number
            v-model:value="rule.refill_per_sec"
            :min="1"
            placeholder="速率/s"
            style="width: 18%"
          />
          <a-checkbox v-model:checked="rule.per_caller">按调用方</a-checkbox>
          <a-button danger size="small" @click="formState.rateLimitRules.splice(idx, 1)">删除</a-button>
        </div>
        <a-button type="dashed" block size="small" @click="addRateLimitRule">+ 添加限流规则</a-button>
      </a-form-item>

      <div class="form-tip-box">
        SSE 路径规则：{{ formState.basePath || `/mcp-servers/${formState.name || '服务名'}` }}/sse
      </div>
      <div class="form-tip-box tip-gap">
        HTTP 路径规则：{{ formState.basePath || `/mcp-servers/${formState.name || '服务名'}` }}
      </div>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import { serviceApi } from '../../../api/console';
import { useUserStore } from '../../../stores/user';
import { getErrorMessage } from '../../../utils/request';
import type {
  McpServicePayload,
  McpServiceSummary,
  McpToolGovernanceConfig,
  McpToolRateLimitRule,
  McpToolRbacRule,
  OpenapiLocation,
} from '../../../types/console';

const RESERVED_MCP_IDS = new Set(['sse', 'messages']);

type SourceType = OpenapiLocation['type'];

interface McpFormState {
  name: string;
  enabled: boolean;
  description: string;
  upstream: string | undefined;
  sourceType: SourceType;
  localPath: string;
  remoteUrl: string;
  inlineContent: string;
  refreshInterval: number;
  include: string[];
  exclude: string[];
  basePath: string | undefined;
  roleHeader: string;
  callerHeader: string;
  auditEnabled: boolean;
  rbacRules: McpToolRbacRule[];
  rateLimitRules: McpToolRateLimitRule[];
}

const props = withDefaults(
  defineProps<{
    open: boolean;
    mode: 'create' | 'edit';
    record?: McpServiceSummary | null;
    submitting?: boolean;
  }>(),
  { record: null, submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: McpServicePayload): void;
}>();

const userStore = useUserStore();
const isAdmin = computed(() => userStore.isAdmin());
const formRef = ref();

function createEmptyForm(): McpFormState {
  return {
    name: '',
    enabled: true,
    description: '',
    upstream: undefined,
    sourceType: isAdmin.value ? 'local' : 'remote',
    localPath: '',
    remoteUrl: '',
    inlineContent: '',
    refreshInterval: 0,
    include: [],
    exclude: [],
    basePath: undefined,
    roleHeader: 'X-Mcp-Role',
    callerHeader: 'X-Mcp-Caller',
    auditEnabled: true,
    rbacRules: [],
    rateLimitRules: [],
  };
}

function hydrateForm(record: McpServiceSummary): McpFormState {
  const source = record.openapi?.source;
  const sourceType: SourceType = source?.type ?? 'local';
  const gov = record.tool_governance;
  return {
    name: record.id,
    enabled: record.enabled ?? true,
    description: record.description || '',
    upstream: record.upstream || undefined,
    sourceType,
    localPath: source?.type === 'local' ? source.path : '',
    remoteUrl: source?.type === 'remote' ? source.url : '',
    inlineContent: source?.type === 'inline' ? source.content : '',
    refreshInterval: source?.type === 'remote' ? source.refresh_interval ?? 0 : 0,
    include: [...(record.openapi?.include ?? [])],
    exclude: [...(record.openapi?.exclude ?? [])],
    basePath: record.base_path || undefined,
    roleHeader: gov?.role_header || 'X-Mcp-Role',
    callerHeader: gov?.caller_header || 'X-Mcp-Caller',
    auditEnabled: gov?.audit_enabled !== false,
    rbacRules: (gov?.rbac ?? []).map((r) => ({
      tool_pattern: r.tool_pattern,
      allowed_roles: [...r.allowed_roles],
    })),
    rateLimitRules: (gov?.rate_limits ?? []).map((r) => ({
      tool_pattern: r.tool_pattern,
      capacity: r.capacity,
      refill_per_sec: r.refill_per_sec,
      per_caller: Boolean(r.per_caller),
    })),
  };
}

function addRbacRule(): void {
  formState.rbacRules.push({ tool_pattern: '', allowed_roles: [] });
}

function addRateLimitRule(): void {
  formState.rateLimitRules.push({
    tool_pattern: '',
    capacity: 10,
    refill_per_sec: 10,
    per_caller: false,
  });
}

const formState = reactive<McpFormState>(createEmptyForm());
const { isDirty, resetBaseline } = useFormDirty(() => formState);

const serviceOptions = ref<{ value: string; label: string }[]>([]);

function validateMcpId(_rule: unknown, value?: string): Promise<void> {
  if (!value) return Promise.resolve();
  if (RESERVED_MCP_IDS.has(value)) {
    return Promise.reject(new Error('服务 ID 不能使用保留字 sse 或 messages'));
  }
  return Promise.resolve();
}

function validateBasePath(_rule: unknown, value?: string): Promise<void> {
  if (!value || value.trim() === '') return Promise.resolve();
  if (!value.trim().startsWith('/')) {
    return Promise.reject(new Error('自定义接入路径必须以 / 开头'));
  }
  return Promise.resolve();
}

// 表单规则（按来源类型动态切换必填项；ID 规则与后端 crates/galax-model/src/config/validation/mcp.rs 对齐，禁止下划线与点号）
const rules = computed(() => ({
  name: [
    { required: true, message: '请输入服务唯一 ID', trigger: 'blur' },
    {
      pattern: /^[A-Za-z0-9-]{1,63}$/,
      message: '格式不正确（仅支持字母、数字和中划线，长度 1-63 位）',
      trigger: 'blur',
    },
    { validator: validateMcpId, trigger: 'blur' },
  ],
  localPath:
    formState.sourceType === 'local'
      ? [{ required: true, message: '请输入规范文件路径', trigger: 'blur' }]
      : [],
  inlineContent:
    formState.sourceType === 'inline'
      ? [{ required: true, message: '请输入 OpenAPI 规范文本内容', trigger: 'blur' }]
      : [],
  remoteUrl:
    formState.sourceType === 'remote'
      ? [
          { required: true, message: '请输入规范 URL', trigger: 'blur' },
          { type: 'url', message: 'URL 格式不正确', trigger: 'blur' },
        ]
      : [],
  refreshInterval:
    formState.sourceType === 'remote'
      ? [{ required: true, message: '请输入刷新间隔', trigger: 'blur' }]
      : [],
}));

// 获取上游微服务列表（轻量接口，不触发全量实例探测）
async function fetchResources(): Promise<void> {
  try {
    const services = (await serviceApi.listNames()) || [];
    serviceOptions.value = services.map((service) => ({
      label: service.name,
      value: service.name,
    }));
  } catch (error) {
    message.warning(`获取上游服务列表失败：${getErrorMessage(error, '请稍后重试')}`);
  }
}

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    void fetchResources();
    if (mode === 'edit' && record) {
      Object.assign(formState, hydrateForm(record));
    } else {
      Object.assign(formState, createEmptyForm());
    }
    resetBaseline();
  },
  { immediate: true }
);

function buildOpenapiSource(form: McpFormState): OpenapiLocation {
  switch (form.sourceType) {
    case 'local':
      return { type: 'local', path: form.localPath.trim() };
    case 'remote':
      return {
        type: 'remote',
        url: form.remoteUrl.trim(),
        refresh_interval: Number(form.refreshInterval ?? 0),
      };
    case 'inline':
      return { type: 'inline', content: form.inlineContent };
  }
}

function buildToolGovernance(form: McpFormState): McpToolGovernanceConfig {
  const rbac = form.rbacRules
    .map((r) => ({
      tool_pattern: r.tool_pattern.trim(),
      allowed_roles: r.allowed_roles.map((x) => x.trim()).filter(Boolean),
    }))
    .filter((r) => r.tool_pattern.length > 0 && r.allowed_roles.length > 0);
  const rate_limits = form.rateLimitRules
    .map((r) => ({
      tool_pattern: r.tool_pattern.trim(),
      capacity: Number(r.capacity) || 1,
      refill_per_sec: Number(r.refill_per_sec) || 1,
      per_caller: Boolean(r.per_caller),
    }))
    .filter((r) => r.tool_pattern.length > 0);
  return {
    role_header: form.roleHeader.trim() || 'X-Mcp-Role',
    caller_header: form.callerHeader.trim() || 'X-Mcp-Caller',
    audit_enabled: form.auditEnabled,
    rbac,
    rate_limits,
  };
}

async function handleFormSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }
  const payload: McpServicePayload = {
    id: formState.name.trim(),
    enabled: formState.enabled,
    description: formState.description.trim() || null,
    base_path: formState.basePath?.trim() || null,
    openapi: {
      source: buildOpenapiSource(formState),
      include: formState.include,
      exclude: formState.exclude,
    },
    upstream: formState.upstream || null,
    tool_governance: buildToolGovernance(formState),
  };
  emit('submit', payload);
}
</script>

<style scoped>
.mono-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}

.tip-gap {
  margin-top: var(--space-2);
}

.gov-row {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}
</style>
