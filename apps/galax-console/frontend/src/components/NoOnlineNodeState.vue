<template>
  <div class="no-node-state" role="status">
    <div class="no-node-icon" aria-hidden="true">
      <CloudServerOutlined />
    </div>
    <div class="no-node-title">{{ title }}</div>
    <p class="no-node-description">{{ description }}</p>
    <div class="node-guide">
      <CodeBlock label="gateway.yaml 接入示例" :code="GUIDE_SNIPPET" copy-text="复制配置" />
    </div>
    <a-button type="primary" :loading="loading" @click="emit('retry')">{{ retryText }}</a-button>
  </div>
</template>

<script setup lang="ts">
import { CloudServerOutlined } from '@ant-design/icons-vue';
import CodeBlock from './CodeBlock.vue';

const GUIDE_SNIPPET = `# 数据面网关 gateway.yaml
observability:
  enabled: true
  port: 9000

console:
  url: "http://<控制台地址>:9001"
  token: "<与 console.yaml 中 console.token 保持一致>"`;

withDefaults(
  defineProps<{
    title?: string;
    description?: string;
    retryText?: string;
    loading?: boolean;
  }>(),
  {
    title: '暂无在线网关节点',
    description: '启动数据面网关并配置 console.url 指向本控制台后，节点会自动注册并展示运行态数据。',
    retryText: '刷新检测',
    loading: false,
  }
);

const emit = defineEmits<{
  (e: 'retry'): void;
}>();
</script>

<style scoped>
.no-node-state {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: var(--space-2);
  padding: var(--space-7) var(--space-6);
  text-align: center;
  background: var(--color-bg-container);
  border: 1px dashed var(--color-border-strong);
  border-radius: var(--radius-lg);
}

.no-node-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 44px;
  height: 44px;
  font-size: 21px;
  color: var(--color-primary);
  background: var(--color-primary-soft);
  border-radius: 50%;
}

.no-node-title {
  margin-top: var(--space-1);
  font-size: var(--font-size-lg);
  font-weight: 600;
  color: var(--color-text-heading);
}

.no-node-description {
  max-width: 520px;
  margin: 0;
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
}

.node-guide {
  width: 100%;
  max-width: 560px;
  margin: var(--space-2) 0 var(--space-3);
  text-align: left;
}

.node-guide :deep(.code-block-content) {
  max-height: 190px;
  padding: var(--space-3) var(--space-4);
  overflow-y: auto;
  font-size: var(--font-size-xs);
}
</style>
