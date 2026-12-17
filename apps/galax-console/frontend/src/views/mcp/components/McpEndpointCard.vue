<template>
  <!-- 接入点摘要卡片（基本信息页签） -->
  <a-card v-if="mode === 'summary'" class="info-card" title="接入点信息" :bordered="false" style="margin-top: 16px;">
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

  <!-- 客户端一键连接集成的配置板（工具页签底部） -->
  <a-card v-else class="info-card" title="客户端集成连接配置" :bordered="false" style="margin-top: 16px;">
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
</template>

<script setup lang="ts">
import { computed, ref } from 'vue';
import { message } from 'ant-design-vue';

const props = withDefaults(
  defineProps<{
    serviceId: string;
    gatewayUrl: string;
    mode?: 'summary' | 'guide';
  }>(),
  { mode: 'guide' }
);

const sseClient = ref('vscode');
const httpClient = ref('vscode');

const clientMap: Record<string, string> = {
  vscode: 'VSCode (Cline)',
  cursor: 'Cursor',
  'claude-desktop': 'Claude Desktop',
};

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

// 兼容无 Clipboard API 环境下的剪贴板降级复制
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
  } catch {
    message.error('复制失败，请手动选择复制');
  }
  document.body.removeChild(textarea);
};

// 一键复制
const copyCode = (text: string) => {
  if (navigator.clipboard && navigator.clipboard.writeText) {
    navigator.clipboard
      .writeText(text)
      .then(() => {
        message.success('已成功复制到剪贴板！');
      })
      .catch(() => {
        fallbackCopy(text);
      });
  } else {
    fallbackCopy(text);
  }
};
</script>

<style scoped>
.info-card {
  border-radius: 8px;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
  margin-bottom: 16px;
}

.info-card :deep(.ant-card-head) {
  border-bottom: 1px solid var(--color-border);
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
