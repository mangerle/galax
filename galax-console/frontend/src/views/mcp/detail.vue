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
        <a-card class="info-card" title="接入点信息" :bordered="false" style="margin-top: 16px;">
          <a-descriptions :column="2" :colon="true">
            <a-descriptions-item label="SSE接入点">
              <a-typography-text copyable style="font-family: monospace;">
                {{ gatewayUrl }}/sse
              </a-typography-text>
            </a-descriptions-item>
            <a-descriptions-item label="Streamable HTTP接入点">
              <a-typography-text copyable style="font-family: monospace;">
                {{ gatewayUrl }}
              </a-typography-text>
            </a-descriptions-item>
          </a-descriptions>
        </a-card>
      </a-tab-pane>

      <!-- Tab 2: 工具 -->
      <a-tab-pane key="tools" tab="工具">
        <a-card class="info-card" :bordered="false">
        <template #title>
          <a-space>
            <span>工具</span>
            <span>({{ toolsList.length }})</span>
          </a-space>
        </template>


          <a-table
            :loading="toolsLoading"
            :dataSource="toolsList"
            :columns="toolColumns"
            rowKey="name"
            bordered
            :pagination="false"
          >
            <template #bodyCell="{ column, record }">
              <!-- 参数渲染 -->
              <template v-if="column.key === 'args'">
                <div v-if="getToolArgs(record.inputSchema ?? record.input_schema).length > 0">
                  <div 
                    v-for="arg in getToolArgs(record.inputSchema ?? record.input_schema)" 
                    :key="arg.name"
                    style="margin-bottom: 6px; font-size: 13px;"
                  >
                    <code style="font-weight: bold; color: #c41d7f;">{{ arg.name }}</code>
                    <span style="color: #8c8c8c; margin: 0 4px;">({{ arg.type }})</span>
                    <a-tag v-if="arg.required" color="red" size="small" style="font-size: 10px; padding: 0 4px;">必填</a-tag>
                    <span style="margin-left: 8px; color: #595959;">{{ arg.description }}</span>
                  </div>
                </div>
                <span v-else style="color: #bfbfbf;">无参数</span>
              </template>


            </template>
          </a-table>
        </a-card>

        <!-- 客户端一键连接集成的配置板 (整合在工具页底部) -->
        <a-card class="info-card" title="客户端集成连接配置" :bordered="false" style="margin-top: 16px;">
          <a-tabs defaultActiveKey="sse">
            <!-- SSE 协议命令 -->
            <a-tab-pane key="sse" tab="SSE 命令行连接">
              <div style="max-width: 800px; margin-top: 12px;">
                <div style="margin-bottom: 16px; display: flex; align-items: center; gap: 12px">
                  <span style="font-weight: bold">目标客户端:</span>
                  <a-select v-model:value="sseClient" style="width: 240px">
                    <a-select-option value="vscode">VSCode (Cline)</a-select-option>
                    <a-select-option value="cursor">Cursor</a-select-option>
                    <a-select-option value="claude-desktop">Claude Desktop</a-select-option>
                  </a-select>
                </div>
                <div style="background: #f7f9fa; padding: 12px 16px; border-radius: 4px; margin-bottom: 12px; font-size: 13px;">
                  使用 <b>{{ clientMap[sseClient] }}</b> 客户端以 SSE 模式安装连接命令，请复制并执行：
                </div>
                
                <div class="code-container">
                  <div class="code-header">
                    <span>INSTALL COMMAND (SSE)</span>
                    <a-button type="link" size="small" style="color: #1890ff" @click="copyCode(sseInstallCommand)">
                      复制命令
                    </a-button>
                  </div>
                  <pre class="code-block"><code>{{ sseInstallCommand }}</code></pre>
                </div>
              </div>
            </a-tab-pane>

            <!-- SSE JSON 原始配置 -->
            <a-tab-pane key="sseJson" tab="SSE JSON 原始配置">
              <div style="max-width: 800px; margin-top: 12px;">
                <div class="code-container">
                  <div class="code-header">
                    <span>JSON CONFIG (SSE)</span>
                    <a-button type="link" size="small" style="color: #1890ff" @click="copyCode(sseJsonText)">
                      复制配置
                    </a-button>
                  </div>
                  <pre class="code-block"><code>{{ sseJsonText }}</code></pre>
                </div>
              </div>
            </a-tab-pane>

            <!-- HTTP 协议命令 -->
            <a-tab-pane key="http" tab="HTTP 命令行连接">
              <div style="max-width: 800px; margin-top: 12px;">
                <div style="margin-bottom: 16px; display: flex; align-items: center; gap: 12px">
                  <span style="font-weight: bold">目标客户端:</span>
                  <a-select v-model:value="httpClient" style="width: 240px">
                    <a-select-option value="vscode">VSCode (Cline)</a-select-option>
                    <a-select-option value="cursor">Cursor</a-select-option>
                    <a-select-option value="claude-desktop">Claude Desktop</a-select-option>
                  </a-select>
                </div>
                <div style="background: #f7f9fa; padding: 12px 16px; border-radius: 4px; margin-bottom: 12px; font-size: 13px;">
                  使用 <b>{{ clientMap[httpClient] }}</b> 客户端以 HTTP 模式安装连接命令，请复制并执行：
                </div>

                <div class="code-container">
                  <div class="code-header">
                    <span>INSTALL COMMAND (HTTP)</span>
                    <a-button type="link" size="small" style="color: #1890ff" @click="copyCode(httpInstallCommand)">
                      复制命令
                    </a-button>
                  </div>
                  <pre class="code-block"><code>{{ httpInstallCommand }}</code></pre>
                </div>
              </div>
            </a-tab-pane>

            <!-- HTTP JSON 原始配置 -->
            <a-tab-pane key="httpJson" tab="HTTP JSON 原始配置">
              <div style="max-width: 800px; margin-top: 12px;">
                <div class="code-container">
                  <div class="code-header">
                    <span>JSON CONFIG (HTTP)</span>
                    <a-button type="link" size="small" style="color: #1890ff" @click="copyCode(httpJsonText)">
                      复制配置
                    </a-button>
                  </div>
                  <pre class="code-block"><code>{{ httpJsonText }}</code></pre>
                </div>
              </div>
            </a-tab-pane>
          </a-tabs>
        </a-card>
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
import { ref, computed, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { useUserStore } from '../../stores/user';
import {
ArrowLeftOutlined, 
  EditOutlined, 
  DeleteOutlined 
} from '@ant-design/icons-vue';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import McpFormDrawer from './components/McpFormDrawer.vue';


const route = useRoute();
const router = useRouter();

// 校验并规范化路径参数：与后端 galax-model/src/config/validation/mcp.rs 及表单规则对齐，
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

// 客户端与命令生成
const sseClient = ref('vscode');
const httpClient = ref('vscode');

const clientMap: Record<string, string> = {
  'vscode': 'VSCode (Cline)',
  'cursor': 'Cursor',
  'claude-desktop': 'Claude Desktop'
};



// 工具列表状态
const toolsLoading = ref(false);
const toolsList = ref<any[]>([]);


const toolColumns = [
  { title: '工具名称', dataIndex: 'name', key: 'name', width: '200px' },
  { title: '描述', dataIndex: 'description', key: 'description' },
  { title: '参数', key: 'args' }
];

// 编辑抽屉状态
const drawerState = ref({
  visible: false
});

// 计算当前网关数据面暴露的端点:协议与端口来自后端 user/info,路径优先使用后端计算好的 endpoint_path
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

// 解析 Tool 入参 Schema
const getToolArgs = (inputSchema: any) => {
  if (!inputSchema || !inputSchema.properties) {
    return [];
  }
  const properties = inputSchema.properties;
  const requiredList = inputSchema.required || [];
  return Object.keys(properties).map(key => {
    const prop = properties[key];
    return {
      name: key,
      type: prop.type || 'any',
      required: requiredList.includes(key),
      description: prop.description || ''
    };
  });
};

// 拼装 JSON 配置
const sseJsonText = computed(() => {
  const id = serviceId.value;
  return JSON.stringify({
    mcpServers: {
      [`galax-mcp-${id}`]: {
        url: `${gatewayUrl.value}/sse`,
        type: 'sse'
      }
    }
  }, null, 2);
});

const httpJsonText = computed(() => {
  const id = serviceId.value;
  return JSON.stringify({
    mcpServers: {
      [`galax-mcp-${id}`]: {
        url: gatewayUrl.value,
        type: 'http'
      }
    }
  }, null, 2);
});

// McpServerCommand 命令行生成算法
const sseInstallCommand = computed(() => {
  const id = serviceId.value;
  const clientKey = sseClient.value;
  const configStr = JSON.stringify({
    url: `${gatewayUrl.value}/sse`,
    type: 'sse'
  });
  return `npx mcp-installer@latest install galax-mcp-${id} --client ${clientKey} --config '${configStr}'`;
});

const httpInstallCommand = computed(() => {
  const id = serviceId.value;
  const clientKey = httpClient.value;
  const configStr = JSON.stringify({
    url: gatewayUrl.value,
    type: 'http'
  });
  return `npx mcp-installer@latest install galax-mcp-${id} --client ${clientKey} --config '${configStr}'`;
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

// 一键复制
const copyCode = (text: string) => {
  if (navigator.clipboard && navigator.clipboard.writeText) {
    navigator.clipboard.writeText(text).then(() => {
      message.success('已成功复制到剪贴板！');
    }).catch(() => {
      fallbackCopy(text);
    });
  } else {
    fallbackCopy(text);
  }
};

const fallbackCopy = (text: string) => {
  const textarea = document.createElement('textarea');
  textarea.value = text;
  textarea.style.position = 'fixed';
  document.body.appendChild(textarea);
  textarea.focus();
  textarea.select();
  try {
    document.execCommand('copy');
    message.success('已复制到剪贴板！');
  } catch (e) {
    message.error('复制失败，请手动选择复制');
  }
  document.body.removeChild(textarea);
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
  background: #fff;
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
  color: #595959;
  transition: color 0.3s;
}

.back-icon:hover {
  color: #1890ff;
}

.header-title {
  font-size: 20px;
  font-weight: 600;
  color: #262626;
}

.edit-btn {
  background: #1890ff;
  border-color: #1890ff;
}

.edit-btn:hover {
  background: #40a9ff;
  border-color: #40a9ff;
}

.delete-btn {
  background: #ff4d4f;
  border-color: #ff4d4f;
}

.delete-btn:hover {
  background: #ff7875;
  border-color: #ff7875;
}

.custom-tabs :deep(.ant-tabs-nav) {
  margin-bottom: 16px;
  background: #fff;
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
  border-bottom: 1px solid #f0f0f0;
  font-weight: bold;
}

.code-container {
  border: 1px solid #d9d9d9;
  border-radius: 4px;
  background: #1e1e1e;
  color: #abb2bf;
  margin-top: 12px;
  overflow: hidden;
}

.code-header {
  background: #282c34;
  padding: 8px 16px;
  border-bottom: 1px solid #181a1f;
  display: flex;
  justify-content: space-between;
  align-items: center;
  font-family: monospace;
  font-size: 12px;
  color: #5c6370;
}

.code-block {
  margin: 0;
  padding: 16px;
  font-family: 'Consolas', 'Fira Code', Courier, monospace;
  font-size: 13px;
  color: #a9b7c6;
  white-space: pre-wrap;
  word-break: break-all;
  background: #1e1e1e;
}
</style>
