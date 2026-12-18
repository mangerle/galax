<template>
  <div>
    <PageHeader
      :title="`MCP 服务：${serviceId}`"
      description="查看接入点、工具能力与客户端集成配置"
      back
      @back="goBack"
    >
      <template #extra>
        <a-button :disabled="!mcpConfig" @click="showEditDrawer">
          <template #icon><EditOutlined /></template>
          编辑
        </a-button>
        <a-popconfirm
          title="确定删除该 MCP 服务吗？"
          ok-text="删除"
          cancel-text="取消"
          @confirm="handleDelete"
        >
          <a-button danger :disabled="!mcpConfig">
            <template #icon><DeleteOutlined /></template>
            删除
          </a-button>
        </a-popconfirm>
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="loadAll" />
    <NoOnlineNodeState
      v-else-if="noOnlineNode"
      description="启动数据面网关后即可查看该 MCP 服务的运行状态与工具能力。"
      @retry="loadAll"
    />
    <a-spin v-else :spinning="loading">
      <a-tabs v-model:activeKey="activeTab">
        <a-tab-pane key="config" tab="基本信息">
          <a-card class="mcp-card" title="基本信息" :bordered="false">
            <a-descriptions :column="2" :colon="true">
              <a-descriptions-item label="服务名称">{{ serviceId }}</a-descriptions-item>
              <a-descriptions-item label="描述">
                {{ mcpConfig?.description || '暂无描述' }}
              </a-descriptions-item>
              <a-descriptions-item label="服务类型">OpenAPI</a-descriptions-item>
              <a-descriptions-item label="后端服务">
                {{ mcpConfig?.upstream || '未关联上游' }}
              </a-descriptions-item>
            </a-descriptions>
          </a-card>

          <McpEndpointCard mode="summary" :service-id="serviceId" :gateway-url="gatewayUrl" />
        </a-tab-pane>

        <a-tab-pane key="tools" tab="工具">
          <a-alert
            v-if="toolsError"
            type="warning"
            show-icon
            class="section-alert"
            :message="toolsError"
          />
          <McpToolsTab :loading="toolsLoading" :tools="toolsList" />
          <McpEndpointCard mode="guide" :service-id="serviceId" :gateway-url="gatewayUrl" />
        </a-tab-pane>
      </a-tabs>
    </a-spin>

    <McpFormDrawer
      :open="drawerVisible"
      mode="edit"
      :record="mcpConfig"
      :submitting="submitting"
      @close="drawerVisible = false"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { DeleteOutlined, EditOutlined } from '@ant-design/icons-vue';
import { useUserStore } from '../../stores/user';
import { useNodeChangeRefresh } from '../../composables/useNodeChangeRefresh';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { isNoOnlineNodeError } from '../../utils/runtimeErrors';
import type {
  McpServicePayload,
  McpServiceSummary,
  McpToolItem,
} from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import McpEndpointCard from './components/McpEndpointCard.vue';
import McpFormDrawer from './components/McpFormDrawer.vue';
import McpToolsTab from './components/McpToolsTab.vue';

const route = useRoute();
const router = useRouter();
const userStore = useUserStore();
const { submitting, runAction } = useMutationFeedback();

// 校验并规范化路径参数：与后端 crates/galax-model/src/config/validation/mcp.rs 及表单规则对齐，
// 仅允许字母、数字和中划线（长度 1-63 位），非法或数组参数置空并引导回列表页。
const MCP_ID_PATTERN = /^[A-Za-z0-9-]{1,63}$/;
const parseServiceId = (raw: unknown): string => {
  if (typeof raw !== 'string') return '';
  return MCP_ID_PATTERN.test(raw) ? raw : '';
};

const serviceId = ref<string>('');
const loading = ref(false);
const loadError = ref('');
const noOnlineNode = ref(false);
const mcpConfig = ref<McpServiceSummary | null>(null);
const activeTab = ref('config');
const drawerVisible = ref(false);

const toolsLoading = ref(false);
const toolsError = ref('');
const toolsList = ref<McpToolItem[]>([]);

// 计算当前网关数据面暴露的端点：协议与端口来自后端 user/info，路径优先使用后端计算好的 endpoint_path
const gatewayUrl = computed(() => {
  const hostname = window.location.hostname;
  const id = serviceId.value;
  const user = userStore.currentUser;
  const proto = user.gatewayProtocol || 'http';
  const port = user.gatewayPort || 8000;
  const rawPath = mcpConfig.value?.endpointPath || mcpConfig.value?.base_path || `/mcp-servers/${id}`;
  const normalizedPath = rawPath.startsWith('/') ? rawPath : `/${rawPath}`;
  return `${proto}://${hostname}:${port}${normalizedPath}`;
});

const goBack = () => {
  router.push('/mcp');
};

const showEditDrawer = () => {
  drawerVisible.value = true;
};

async function fetchMcpDetail(): Promise<void> {
  const targetId = serviceId.value;
  loading.value = true;
  loadError.value = '';
  noOnlineNode.value = false;
  try {
    const services = (await mcpApi.list()) || [];
    if (targetId !== serviceId.value) return;
    const matched = services.find((item) => item.id === targetId);
    if (!matched) {
      mcpConfig.value = null;
      loadError.value = `未找到 MCP 服务 [${targetId}] 的配置`;
      return;
    }
    mcpConfig.value = matched;
  } catch (error) {
    if (targetId !== serviceId.value) return;
    if (isNoOnlineNodeError(error)) {
      noOnlineNode.value = true;
      mcpConfig.value = null;
    } else {
      loadError.value = getErrorMessage(error, '加载 MCP 服务详情失败');
    }
  } finally {
    if (targetId === serviceId.value) {
      loading.value = false;
    }
  }
}

async function fetchMcpTools(): Promise<void> {
  const targetId = serviceId.value;
  toolsLoading.value = true;
  toolsError.value = '';
  try {
    const tools = (await mcpApi.listTools(targetId)) || [];
    if (targetId !== serviceId.value) return;
    toolsList.value = tools;
  } catch (error) {
    if (targetId !== serviceId.value) return;
    toolsList.value = [];
    toolsError.value = isNoOnlineNodeError(error)
      ? ''
      : getErrorMessage(error, '获取工具列表失败');
  } finally {
    if (targetId === serviceId.value) {
      toolsLoading.value = false;
    }
  }
}

async function loadAll(): Promise<void> {
  await Promise.all([fetchMcpDetail(), fetchMcpTools()]);
}

useNodeChangeRefresh(loadAll);

async function handleDrawerSubmit(payload: McpServicePayload): Promise<void> {
  await runAction({
    action: () => mcpApi.update(payload.id, payload),
    successMessage: '更新 MCP 服务成功',
    errorMessage: '更新 MCP 服务失败',
    onSuccess: async () => {
      drawerVisible.value = false;
      await loadAll();
    },
    refreshConfigStatus: true,
  });
}

async function handleDelete(): Promise<void> {
  await runAction({
    action: () => mcpApi.remove(serviceId.value),
    successMessage: `已删除 MCP 服务 [${serviceId.value}]`,
    errorMessage: '删除 MCP 服务失败',
    onSuccess: () => {
      router.push('/mcp');
    },
    refreshConfigStatus: true,
  });
}

watch(
  () => route.query.id,
  (rawId) => {
    const parsed = parseServiceId(rawId);
    serviceId.value = parsed;
    if (!parsed) {
      message.error('参数错误');
      goBack();
      return;
    }
    mcpConfig.value = null;
    toolsList.value = [];
    toolsError.value = '';
    loadError.value = '';
    noOnlineNode.value = false;
    void loadAll();
  },
  { immediate: true }
);
</script>

<style scoped>
.mcp-card {
  margin-bottom: var(--space-4);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.section-alert {
  margin-bottom: var(--space-4);
}
</style>
