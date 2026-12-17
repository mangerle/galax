<template>
  <AppDrawer
    ref="drawerRef"
    :title="mode === 'create' ? '添加 MCP 服务' : '编辑 MCP 服务'"
    :width="600"
    :open="visible"
    :dirty="isDirty"
    :submitting="submitting"
    @close="onClose"
  >
    <template #extra>
      <a-space>
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleFormSubmit">确定</a-button>
      </a-space>
    </template>
    <a-form :model="formState" layout="vertical" ref="formRef" :rules="rules">
      <!-- 1. 服务唯一 ID -->
      <a-form-item label="服务唯一 ID" name="name">
        <a-input
          v-model:value="formState.name"
          :disabled="mode === 'edit'"
          placeholder="请输入服务唯一 ID，例：petstore"
        />
      </a-form-item>

      <!-- 2. 启用状态 -->
      <a-form-item label="启用" name="enabled">
        <a-switch v-model:checked="formState.enabled" />
      </a-form-item>

      <!-- 描述 -->
      <a-form-item label="描述" name="description">
        <a-textarea
          v-model:value="formState.description"
          placeholder="请输入服务描述"
          :rows="2"
        />
      </a-form-item>

      <!-- 3. 上游服务（tools/call 转发目标，复用网关服务发现 + LB） -->
      <a-form-item label="上游服务" name="upstream">
        <a-select
          v-model:value="formState.upstream"
          show-search
          placeholder="请选择网关内注册的后端微服务"
          :options="serviceOptions"
        />
      </a-form-item>

      <a-divider />

      <!-- 4. OpenAPI 规范来源 -->
      <div class="sub-form-box">
        <div class="sub-form-title">OpenAPI 规范来源</div>
        <a-form-item label="来源类型" name="sourceType">
          <a-radio-group v-model:value="formState.sourceType">
            <a-radio v-if="isAdmin || formState.sourceType === 'local'" value="local" :disabled="!isAdmin">本地文件</a-radio>
            <a-radio value="remote">远程 URL</a-radio>
            <a-radio value="inline">内联文本</a-radio>
          </a-radio-group>
        </a-form-item>

        <!-- 本地文件路径 -->
        <a-form-item v-if="formState.sourceType === 'local'" label="规范文件路径" name="localPath">
          <a-input
            v-model:value="formState.localPath"
            placeholder="网关机器上的 OpenAPI 规范文件路径，例: /data/specs/petstore.json"
          />
        </a-form-item>

        <!-- 内联文本 -->
        <a-form-item v-else-if="formState.sourceType === 'inline'" label="OpenAPI 规范内容 (JSON/YAML)" name="inlineContent">
          <a-textarea
            v-model:value="formState.inlineContent"
            :rows="6"
            placeholder="直接贴入 OpenAPI JSON 或 YAML 文本"
          />
        </a-form-item>

        <!-- 远程 URL -->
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
              :min="0"
              style="width: 100%"
              placeholder="默认 300 秒"
            />
          </a-form-item>
        </template>
      </div>

      <a-form-item
        label="自定义接入路径"
        name="basePath"
        tooltip="可选，覆盖全局 mcp.path_prefix/{id} 默认规则，须以 / 开头"
      >
        <a-input
          v-model:value="formState.basePath"
          placeholder="可选，例如: /custom-mcp/petstore"
          allow-clear
        />
      </a-form-item>

      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="工具白名单 (include)" tooltip="仅暴露指定的 operationId，留空不限制">
            <a-select
              v-model:value="formState.include"
              mode="tags"
              placeholder="输入 operationId 后回车"
              style="width: 100%"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="工具黑名单 (exclude)" tooltip="排除指定的 operationId">
            <a-select
              v-model:value="formState.exclude"
              mode="tags"
              placeholder="输入 operationId 后回车"
              style="width: 100%"
            />
          </a-form-item>
        </a-col>
      </a-row>

      <div class="tip-box">
        SSE 路径规则：{{ formState.basePath || `/mcp-servers/${formState.name || '服务名'}` }}/sse
      </div>
      <div class="tip-box" style="margin-top: 8px;">
        HTTP 路径规则：{{ formState.basePath || `/mcp-servers/${formState.name || '服务名'}` }}
      </div>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { ref, watch, computed } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import { serviceApi } from '../../../api/console';
import { useUserStore } from '../../../stores/user';

const RESERVED_MCP_IDS = new Set(['sse', 'messages']);

const props = withDefaults(
  defineProps<{
    visible: boolean;
    mode: 'create' | 'edit';
    record?: any;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits(['close', 'submit']);

const userStore = useUserStore();
const isAdmin = computed(() => userStore.isAdmin());
const formRef = ref();

// 表单状态
const formState = ref({
  name: '',
  enabled: true,
  description: '',
  upstream: undefined as string | undefined,
  sourceType: (isAdmin.value ? 'local' : 'remote') as 'local' | 'remote' | 'inline',
  localPath: '',
  remoteUrl: '',
  inlineContent: '',
  refreshInterval: 300,
  // 工具白名单与黑名单（按 operationId 过滤）
  include: [] as string[],
  exclude: [] as string[],
  basePath: undefined as string | undefined
});

const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState.value);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

// 选项列表
const serviceOptions = ref<{ value: string; label: string }[]>([]);

const validateMcpId = (_: unknown, value: string): Promise<void> => {
  if (!value) return Promise.resolve();
  if (RESERVED_MCP_IDS.has(value)) {
    return Promise.reject('服务 ID 不能使用保留字 sse 或 messages');
  }
  return Promise.resolve();
};

// 表单规则（按来源类型动态切换必填项；ID 规则与后端 crates/galax-model/src/config/validation/mcp.rs 对齐，禁止下划线与点号）
const rules = computed(() => ({
  name: [
    { required: true, message: '请输入服务唯一 ID', trigger: 'blur' },
    { pattern: /^[A-Za-z0-9-]{1,63}$/, message: '格式不正确 (仅支持字母、数字和中划线，长度 1-63 位)', trigger: 'blur' },
    { validator: validateMcpId, trigger: 'blur' }
  ],
  upstream: [{ required: true, message: '请选择上游服务', trigger: 'change' }],
  localPath: formState.value.sourceType === 'local'
    ? [{ required: true, message: '请输入规范文件路径', trigger: 'blur' }]
    : [],
  inlineContent: formState.value.sourceType === 'inline'
    ? [{ required: true, message: '请输入 OpenAPI 规范文本内容', trigger: 'blur' }]
    : [],
  remoteUrl: formState.value.sourceType === 'remote'
    ? [
        { required: true, message: '请输入规范 URL', trigger: 'blur' },
        { type: 'url', message: 'URL 格式不正确', trigger: 'blur' }
      ]
    : [],
  refreshInterval: formState.value.sourceType === 'remote'
    ? [{ required: true, message: '请输入刷新间隔', trigger: 'blur' }]
    : []
}));

// 获取上游微服务列表（轻量接口，不触发全量实例探测）
const fetchResources = async () => {
  try {
    const services = (await serviceApi.listNames()) || [];
    serviceOptions.value = services.map((s) => ({ label: s.name, value: s.name }));
  } catch (e) {
    console.error('获取上游服务列表失败', e);
  }
};

// 监听可见性，回填数据
watch(() => props.visible, (newVal) => {
  if (newVal) {
    fetchResources();
    if (props.mode === 'edit' && props.record) {
      const rec = props.record;
      const source = rec.openapi?.source || {};
      const sourceType = source.type || 'local';
      formState.value = {
        name: rec.id || rec.name,
        enabled: rec.enabled ?? true,
        description: rec.description || '',
        upstream: rec.upstream || undefined,
        sourceType,
        localPath: sourceType === 'local' ? source.path || '' : '',
        remoteUrl: sourceType === 'remote' ? source.url || '' : '',
        inlineContent: sourceType === 'inline' ? source.content || '' : '',
        refreshInterval: sourceType === 'remote' ? source.refresh_interval ?? 300 : 300,
        // 回填工具白名单与黑名单
        include: rec.openapi?.include || [],
        exclude: rec.openapi?.exclude || [],
        basePath: rec.base_path || undefined
      };
      resetBaseline();
    } else {
      formState.value = {
        name: '',
        enabled: true,
        description: '',
        upstream: undefined,
        sourceType: isAdmin.value ? 'local' : 'remote',
        localPath: '',
        remoteUrl: '',
        inlineContent: '',
        refreshInterval: 300,
        include: [],
        exclude: [],
        basePath: undefined
      };
      resetBaseline();
    }
  }
});

// 提交表单
const handleFormSubmit = () => {
  formRef.value.validate().then(() => {
    const f = formState.value;
    // 构造与后端 McpServiceConfig 严格对齐的提交结构
    let source: any = { type: f.sourceType };
    if (f.sourceType === 'local') {
      source.path = f.localPath;
    } else if (f.sourceType === 'remote') {
      source.url = f.remoteUrl;
      source.refresh_interval = Number(f.refreshInterval);
    } else if (f.sourceType === 'inline') {
      source.content = f.inlineContent;
    }

    const submitData: any = {
      id: f.name,
      enabled: f.enabled,
      description: f.description || null,
      base_path: f.basePath || null,
      openapi: {
        source,
        include: f.include,
        exclude: f.exclude
      },
      upstream: f.upstream || null
    };

    emit('submit', submitData);
  }).catch((err: any) => {
    console.error('表单校验未通过', err);
  });
};

const onClose = () => {
  emit('close');
};
</script>

<style scoped>
.tip-box {
  color: var(--color-text-placeholder);
  background: var(--color-bg-muted);
  border-radius: 6px;
  padding: 8px 12px;
  font-size: 13px;
  line-height: 1.6;
}
.sub-form-box {
  background: #f5f7fa;
  border-radius: 8px;
  padding: 16px;
  margin-bottom: 16px;
  border: 1px dashed #d9d9d9;
}
.sub-form-title {
  font-weight: bold;
  margin-bottom: 12px;
  color: var(--color-text-heading);
  font-size: 14px;
}
</style>
