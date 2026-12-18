<template>
  <AppDrawer :open="open" :title="drawerTitle" size="lg" @close="emit('close')">
    <div v-if="service" class="detail-stack">
      <a-form layout="vertical" class="readonly-form">
        <a-form-item label="服务唯一 ID">
          <span class="readonly-value mono-text">{{ service.id }}</span>
        </a-form-item>
        <a-form-item label="启用">
          <StatusTag :tone="service.enabled ? 'success' : 'neutral'" :dot="service.enabled">
            {{ service.enabled ? '已启用' : '未启用' }}
          </StatusTag>
        </a-form-item>
        <a-form-item label="描述">
          <span v-if="service.description" class="readonly-value">{{ service.description }}</span>
          <span v-else class="readonly-value muted-text">暂无描述</span>
        </a-form-item>
        <a-form-item label="上游服务">
          <span class="readonly-value mono-text">{{ service.upstream || '未关联上游' }}</span>
        </a-form-item>

        <div class="form-section-box">
          <div class="form-section-box-title">OpenAPI 规范来源</div>
          <a-form-item label="来源类型">
            <span class="readonly-value">{{ sourceTypeLabel }}</span>
          </a-form-item>
          <template v-if="source?.type === 'local'">
            <a-form-item label="规范文件路径">
              <span class="readonly-value mono-text">{{ source.path }}</span>
            </a-form-item>
          </template>
          <template v-else-if="source?.type === 'inline'">
            <a-form-item label="OpenAPI 规范内容 (JSON/YAML)">
              <a-textarea
                :value="source.content"
                class="mono-textarea"
                :rows="6"
                readonly
              />
            </a-form-item>
          </template>
          <template v-else-if="source?.type === 'remote'">
            <a-form-item label="规范 URL">
              <span class="readonly-value mono-text">{{ source.url }}</span>
            </a-form-item>
            <a-form-item label="刷新间隔（秒）">
              <span class="readonly-value numeric-text">
                {{ source.refresh_interval ?? 0 }}
              </span>
            </a-form-item>
          </template>
          <a-form-item v-else label="规范来源">
            <span class="readonly-value muted-text">未配置规范来源</span>
          </a-form-item>
        </div>

        <a-form-item label="自定义接入路径">
          <span class="readonly-value mono-text">{{ basePathText }}</span>
        </a-form-item>

        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="工具白名单 (include)">
              <a-space v-if="service.openapi?.include?.length" size="small" wrap>
                <StatusTag
                  v-for="item in service.openapi.include"
                  :key="item"
                  tone="primary"
                  class="mono-text"
                >
                  {{ item }}
                </StatusTag>
              </a-space>
              <span v-else class="readonly-value muted-text">未限制</span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="工具黑名单 (exclude)">
              <a-space v-if="service.openapi?.exclude?.length" size="small" wrap>
                <StatusTag
                  v-for="item in service.openapi.exclude"
                  :key="item"
                  tone="danger"
                  class="mono-text"
                >
                  {{ item }}
                </StatusTag>
              </a-space>
              <span v-else class="readonly-value muted-text">未配置</span>
            </a-form-item>
          </a-col>
        </a-row>

        <div class="form-tip-box">SSE 路径规则：{{ basePathText }}/sse</div>
        <div class="form-tip-box tip-gap">HTTP 路径规则：{{ basePathText }}</div>

        <a-divider orientation="left" class="section-divider">运行状态</a-divider>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="8">
            <a-form-item label="健康状态">
              <a-tooltip
                :title="service.healthy ? '服务健康检查正常' : service.errorMsg || '服务当前不健康'"
              >
                <StatusTag :tone="service.healthy ? 'success' : 'danger'" dot>
                  {{ service.healthy ? '健康' : '异常' }}
                </StatusTag>
              </a-tooltip>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="8">
            <a-form-item label="工具数量">
              <span class="readonly-value numeric-text">{{ service.toolCount ?? 0 }}</span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="8">
            <a-form-item label="实际接入路径">
              <span class="readonly-value mono-text">{{ endpointPath }}</span>
            </a-form-item>
          </a-col>
        </a-row>
        <a-alert
          v-if="service.errorMsg"
          type="error"
          show-icon
          class="detail-alert"
          :message="service.errorMsg"
        />
      </a-form>

      <div class="detail-tools">
        <a-alert
          v-if="toolsError"
          type="warning"
          show-icon
          class="detail-alert"
          :message="toolsError"
        />
        <McpToolsTab :loading="toolsLoading" :tools="tools" />
      </div>
    </div>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { mcpApi } from '../../../api/console';
import { getErrorMessage } from '../../../utils/request';
import type { McpServiceSummary, McpToolItem } from '../../../types/console';
import AppDrawer from '../../../components/AppDrawer.vue';
import StatusTag from '../../../components/StatusTag.vue';
import McpToolsTab from './McpToolsTab.vue';

const props = defineProps<{
  open: boolean;
  service: McpServiceSummary | null;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const SOURCE_TYPE_LABELS: Record<string, string> = {
  local: '本地文件',
  remote: '远程 URL',
  inline: '内联文本',
};

const tools = ref<McpToolItem[]>([]);
const toolsLoading = ref(false);
const toolsError = ref('');

const drawerTitle = computed(() =>
  props.service ? `MCP 服务详情：${props.service.id}` : 'MCP 服务详情'
);

const source = computed(() => props.service?.openapi?.source);

const sourceTypeLabel = computed(() => {
  const type = source.value?.type;
  if (!type) {
    return '未配置';
  }
  return SOURCE_TYPE_LABELS[type] ?? type;
});

const basePathText = computed(
  () => props.service?.base_path || `/mcp-servers/${props.service?.id || '服务名'}`
);

const endpointPath = computed(() => {
  const raw = props.service?.endpointPath || props.service?.base_path || '';
  if (!raw) {
    return '-';
  }
  return raw.startsWith('/') ? raw : `/${raw}`;
});

async function fetchTools(serviceId: string): Promise<void> {
  toolsLoading.value = true;
  toolsError.value = '';
  try {
    const list = (await mcpApi.listTools(serviceId)) || [];
    // 仅当抽屉仍停留在该服务时回填，避免快速切换条目时旧响应覆盖新内容
    if (props.service?.id !== serviceId) return;
    tools.value = list;
  } catch (error) {
    if (props.service?.id !== serviceId) return;
    tools.value = [];
    toolsError.value = getErrorMessage(error, '获取工具列表失败');
  } finally {
    if (props.service?.id === serviceId) {
      toolsLoading.value = false;
    }
  }
}

watch(
  () => [props.open, props.service?.id] as const,
  ([open, serviceId]) => {
    if (!open || !serviceId) return;
    tools.value = [];
    toolsError.value = '';
    void fetchTools(serviceId);
  },
  { immediate: true }
);
</script>

<style scoped>
.tip-gap {
  margin-top: var(--space-2);
}

.detail-alert {
  margin-top: var(--space-3);
}

.detail-tools {
  margin-top: var(--space-4);
}
</style>
