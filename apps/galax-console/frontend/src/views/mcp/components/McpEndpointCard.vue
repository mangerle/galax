<template>
  <!-- 接入点摘要卡片（基本信息页签） -->
  <a-card v-if="mode === 'summary'" class="mcp-card" title="接入点信息" :bordered="false">
    <a-descriptions :column="2" :colon="true">
      <a-descriptions-item label="SSE 接入点">
        <div class="endpoint-line">
          <code class="endpoint-url">{{ gatewayUrl }}/sse</code>
          <a-button
            type="link"
            size="small"
            class="copy-button"
            @click="copyEndpoint(`${gatewayUrl}/sse`)"
          >
            复制
          </a-button>
        </div>
      </a-descriptions-item>
      <a-descriptions-item label="Streamable HTTP 接入点">
        <div class="endpoint-line">
          <code class="endpoint-url">{{ gatewayUrl }}</code>
          <a-button
            type="link"
            size="small"
            class="copy-button"
            @click="copyEndpoint(gatewayUrl)"
          >
            复制
          </a-button>
        </div>
      </a-descriptions-item>
    </a-descriptions>
  </a-card>

  <!-- 客户端一键连接集成的配置板（工具页签底部） -->
  <a-card v-else class="mcp-card" title="客户端集成连接配置" :bordered="false">
    <a-tabs v-model:activeKey="activeTab">
      <a-tab-pane key="sse" tab="SSE 命令行连接">
        <div class="guide-panel">
          <div class="guide-client-row">
            <span class="guide-label">目标客户端</span>
            <a-select v-model:value="sseClient" class="client-select" :options="clientOptions" />
          </div>
          <p class="guide-hint">
            使用 <strong>{{ clientMap[sseClient] }}</strong> 客户端以 SSE 模式安装连接命令，请复制并执行：
          </p>
          <CodeBlock label="INSTALL COMMAND (SSE)" :code="sseInstallCommand" />
        </div>
      </a-tab-pane>

      <a-tab-pane key="sseJson" tab="SSE JSON 原始配置">
        <div class="guide-panel">
          <CodeBlock label="JSON CONFIG (SSE)" :code="sseJsonText" />
        </div>
      </a-tab-pane>

      <a-tab-pane key="http" tab="HTTP 命令行连接">
        <div class="guide-panel">
          <div class="guide-client-row">
            <span class="guide-label">目标客户端</span>
            <a-select v-model:value="httpClient" class="client-select" :options="clientOptions" />
          </div>
          <p class="guide-hint">
            使用 <strong>{{ clientMap[httpClient] }}</strong> 客户端以 HTTP 模式安装连接命令，请复制并执行：
          </p>
          <CodeBlock label="INSTALL COMMAND (HTTP)" :code="httpInstallCommand" />
        </div>
      </a-tab-pane>

      <a-tab-pane key="httpJson" tab="HTTP JSON 原始配置">
        <div class="guide-panel">
          <CodeBlock label="JSON CONFIG (HTTP)" :code="httpJsonText" />
        </div>
      </a-tab-pane>
    </a-tabs>
  </a-card>
</template>

<script setup lang="ts">
import { computed, ref } from 'vue';
import CodeBlock from '../../../components/CodeBlock.vue';
import { useClipboard } from '../../../composables/useClipboard';

type ClientId = 'vscode' | 'cursor' | 'claude-desktop';

const props = withDefaults(
  defineProps<{
    serviceId: string;
    gatewayUrl: string;
    mode?: 'summary' | 'guide';
  }>(),
  { mode: 'guide' }
);

const activeTab = ref('sse');
const sseClient = ref<ClientId>('vscode');
const httpClient = ref<ClientId>('vscode');
const { copy } = useClipboard();

const clientMap: Record<ClientId, string> = {
  vscode: 'VSCode (Cline)',
  cursor: 'Cursor',
  'claude-desktop': 'Claude Desktop',
};

const clientOptions: Array<{ label: string; value: ClientId }> = [
  { label: clientMap.vscode, value: 'vscode' },
  { label: clientMap.cursor, value: 'cursor' },
  { label: clientMap['claude-desktop'], value: 'claude-desktop' },
];

function copyEndpoint(url: string): void {
  void copy(url);
}

// 拼装 JSON 配置
const sseJsonText = computed(() =>
  JSON.stringify(
    {
      mcpServers: {
        [`galax-mcp-${props.serviceId}`]: {
          url: `${props.gatewayUrl}/sse`,
          type: 'sse',
        },
      },
    },
    null,
    2
  )
);

const httpJsonText = computed(() =>
  JSON.stringify(
    {
      mcpServers: {
        [`galax-mcp-${props.serviceId}`]: {
          url: props.gatewayUrl,
          type: 'http',
        },
      },
    },
    null,
    2
  )
);

// McpServerCommand 命令行生成算法
const sseInstallCommand = computed(() => {
  const configStr = JSON.stringify({
    url: `${props.gatewayUrl}/sse`,
    type: 'sse',
  });
  return `npx mcp-installer@latest install galax-mcp-${props.serviceId} --client ${sseClient.value} --config '${configStr}'`;
});

const httpInstallCommand = computed(() => {
  const configStr = JSON.stringify({
    url: props.gatewayUrl,
    type: 'http',
  });
  return `npx mcp-installer@latest install galax-mcp-${props.serviceId} --client ${httpClient.value} --config '${configStr}'`;
});
</script>

<style scoped>
.mcp-card {
  margin-top: var(--space-4);
  margin-bottom: var(--space-4);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.endpoint-line {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
  min-width: 0;
}

.endpoint-url {
  font-family: var(--font-mono);
  font-size: var(--font-size-sm);
  color: var(--color-text-heading);
  word-break: break-all;
}

.copy-button {
  padding: 0;
}

.guide-panel {
  max-width: 800px;
  margin-top: var(--space-3);
}

.guide-client-row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  flex-wrap: wrap;
  margin-bottom: var(--space-4);
}

.guide-label {
  font-weight: 600;
  color: var(--color-text-heading);
}

.client-select {
  width: 240px;
  max-width: 100%;
}

.guide-hint {
  padding: var(--space-3) var(--space-4);
  margin-bottom: var(--space-3);
  font-size: var(--font-size-sm);
  line-height: 1.6;
  color: var(--color-text-secondary);
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
}
</style>
