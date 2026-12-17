<template>
  <div style="background: #f0f2f5; padding: 24px; min-height: auto; padding-bottom: 48px;">
    <!-- 头部操作栏 (100% 高保真对齐原图) -->
    <div class="detail-header">
      <div class="header-left">
        <ArrowLeftOutlined @click="goBack" class="back-icon" />
        <span class="header-title">MCP 服务: {{ serviceId }}</span>
      </div>
      <div class="header-right">
        <a-space>
          <a-button type="primary" class="edit-btn" @click="showEditDrawer">
            <template #icon><EditOutlined /></template>
            编辑
          </a-button>
          <a-popconfirm
            title="确定要删除这个 MCP 服务吗？"
            ok-text="确定"
            cancel-text="取消"
            @confirm="handleDelete"
          >
            <a-button type="primary" danger class="delete-btn">
              <template #icon><DeleteOutlined /></template>
              删除
            </a-button>
          </a-popconfirm>
        </a-space>
      </div>
    </div>

    <!-- 页签栏看板 -->
    <a-spin :spinning="loading">
      <a-tabs v-model:activeKey="activeTab" class="custom-tabs">
        <!-- Tab 1: 基本信息 -->
        <a-tab-pane key="config" tab="基本信息">
          <!-- 基本信息卡片 -->
          <a-card class="info-card" title="基本信息" :bordered="false">
            <a-descriptions :column="2" :colon="true">
              <a-descriptions-item label="服务名称">{{ serviceId }}</a-descriptions-item>
              <a-descriptions-item label="描述">{{ mcpConfig?.description || '暂无描述' }}</a-descriptions-item>
              <a-descriptions-item label="服务类型">OpenAPI</a-descriptions-item>
              <a-descriptions-item label="后端服务">{{ mcpConfig?.upstream || '未关联上游' }}</a-descriptions-item>
            </a-descriptions>
          </a-card>

          <!-- 接入点信息卡片 -->
          <McpEndpointCard mode="summary" :service-id="serviceId" :gateway-url="gatewayUrl" />
        </a-tab-pane>

        <!-- Tab 2: 工具 -->
        <a-tab-pane key="tools" tab="工具">
          <McpToolsTab :loading="toolsLoading" :tools="toolsList" />
          <McpEndpointCard mode="guide" :service-id="serviceId" :gateway-url="gatewayUrl" />
        </a-tab-pane>
      </a-tabs>
    </a-spin>

    <!-- 编辑表单抽屉组件 -->
    <McpFormDrawer
      :visible="drawerState.visible"
      mode="edit"
      :record="mcpConfig"
      :submitting="submitting"
      @close="closeDrawer"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { ArrowLeftOutlined, DeleteOutlined, EditOutlined } from '@ant-design/icons-vue';
import { useUserStore } from '../../stores/user';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import McpEndpointCard from './components/McpEndpointCard.vue';
import McpFormDrawer from './components/McpFormDrawer.vue';
import McpToolsTab from './components/McpToolsTab.vue';

const route = useRoute();
const router = useRouter();

// 校验并规范化路径参数：与后端 crates/galax-model/src/config/validation/mcp.rs 及表单规则对齐，
// 仅允许字母、数字和中划线（长度 1-63 位），非法或数组参数置空并引导回列表页。
const MCP_ID_PATTERN = /^[A-Za-z0-9-]{1,63}$/;
const parseServiceId = (raw: unknown): string => {
  if (typeof raw !== 'string') return '';
  return MCP_ID_PATTERN.test(raw) ? raw : '';
};

const serviceId = ref<string>('');
const loading = ref(false);
const submitting = ref(false);
const mcpConfig = ref<any>(null);
const activeTab = ref('config');

// 工具列表状态
const toolsLoading = ref(false);
const toolsList = ref<any[]>([]);

// 编辑抽屉状态
const drawerState = ref({
  visible: false,
});

// 计算当前网关数据面暴露的端点：协议与端口来自后端 user/info，路径优先使用后端计算好的 endpoint_path
const gatewayUrl = computed(() => {
  const hostname = window.location.hostname;
  const id = serviceId.value;
  const user = useUserStore().currentUser;
  const proto = user.gatewayProtocol || 'http';
  const port = user.gatewayPort || 8000;
  const rawPath = mcpConfig.value?.endpointPath || mcpConfig.value?.base_path || `/mcp-servers/${id}`;
  const normalizedPath = rawPath.startsWith('/') ? rawPath : `/${rawPath}`;
  return `${proto}://${hostname}:${port}${normalizedPath}`;
});

// 返回列表
const goBack = () => {
  router.push('/mcp');
};

// 显示编辑抽屉
const showEditDrawer = () => {
  drawerState.value.visible = true;
};

const closeDrawer = () => {
  drawerState.value.visible = false;
};

// 提交修改
const handleDrawerSubmit = async (submitData: Record<string, unknown>) => {
  submitting.value = true;
  try {
    await mcpApi.update(String(submitData.id), submitData);
    message.success('更新 MCP 服务成功');
    closeDrawer();
    await Promise.all([fetchMcpDetail(), fetchMcpTools()]);
  } catch (e) {
    message.error(getErrorMessage(e, '保存失败'));
  } finally {
    submitting.value = false;
  }
};

// 删除服务
const handleDelete = async () => {
  try {
    await mcpApi.remove(serviceId.value);
    message.success(`已删除 MCP 服务 [${serviceId.value}]`);
    router.push('/mcp');
  } catch (e) {
    message.error(getErrorMessage(e, '删除失败'));
  }
};

// 获取 MCP 详情配置
const fetchMcpDetail = async () => {
  loading.value = true;
  try {
    const res = (await mcpApi.list()) || [];
    const matched = res.find((item) => item.id === serviceId.value);
    if (matched) {
      mcpConfig.value = matched;
    } else {
      message.error('未找到对应 MCP 服务配置');
    }
  } catch (e) {
    message.error(getErrorMessage(e, '获取服务详情失败'));
  } finally {
    loading.value = false;
  }
};

// 获取已载入工具箱列表
const fetchMcpTools = async () => {
  toolsLoading.value = true;
  try {
    toolsList.value = (await mcpApi.listTools(serviceId.value)) || [];
  } catch (e) {
    message.error(getErrorMessage(e, '获取工具列表失败'));
  } finally {
    toolsLoading.value = false;
  }
};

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
    fetchMcpDetail();
    fetchMcpTools();
  },
  { immediate: true }
);
</script>

<style scoped>
.detail-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 24px;
  background: var(--color-bg-container);
  padding: 16px 24px;
  border-radius: 8px;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
}

.header-left {
  display: flex;
  align-items: center;
  gap: 16px;
}

.back-icon {
  font-size: 18px;
  cursor: pointer;
  color: var(--color-text-secondary);
  transition: color 0.3s;
}

.back-icon:hover {
  color: var(--color-primary);
}

.header-title {
  font-size: 20px;
  font-weight: 600;
  color: var(--color-text-heading);
}

.edit-btn {
  background: var(--color-primary);
  border-color: var(--color-primary);
}

.edit-btn:hover {
  background: #40a9ff;
  border-color: #40a9ff;
}

.delete-btn {
  background: var(--color-danger);
  border-color: var(--color-danger);
}

.delete-btn:hover {
  background: #ff7875;
  border-color: #ff7875;
}

.custom-tabs :deep(.ant-tabs-nav) {
  margin-bottom: 16px;
  background: var(--color-bg-container);
  padding: 0 24px;
  border-radius: 8px 8px 0 0;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
}

.info-card {
  border-radius: 8px;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
  margin-bottom: 16px;
}

.info-card :deep(.ant-card-head) {
  border-bottom: 1px solid var(--color-border);
  font-weight: bold;
}
</style>
