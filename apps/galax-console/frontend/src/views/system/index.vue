<template>
  <div>
    <PageHeader title="系统设置">
      <template #extra>
        <RefreshButton :loading="loading" @click="fetchInfo" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchInfo" />
    <NoOnlineNodeState
      v-else-if="noOnlineNode"
      description="启动数据面网关后即可查看当前所选节点的网关版本、监听端口与运行配置。"
      :loading="loading"
      @retry="fetchInfo"
    />
    <a-spin v-else :spinning="loading">
      <a-descriptions title="网关基本信息" bordered :column="2">
        <a-descriptions-item label="系统版本">
          {{ info?.version ?? '-' }}
          <StatusTag
            v-if="info?.buildProfile"
            :tone="info.buildProfile === 'release' ? 'success' : 'warning'"
            class="inline-tag"
          >
            {{ info.buildProfile }}
          </StatusTag>
        </a-descriptions-item>
        <a-descriptions-item label="启动时间">
          {{ info ? formatDateTimeMs(info.startedAtMs) : '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="运行时长">
          {{ info ? uptimeText : '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="Pingora 线程数">
          {{ info?.pingoraThreads ?? '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局建连超时">
          {{ formatSeconds(info?.connectTimeoutSecs, '默认 5 秒') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局读超时">
          {{ formatSeconds(info?.readTimeoutSecs, '默认 (HTTP 30s / WS 300s)') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局写超时">
          {{ formatSeconds(info?.writeTimeoutSecs, '默认 (HTTP 30s / WS 300s)') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局空闲超时">
          {{ formatSeconds(info?.idleTimeoutSecs, '默认 (HTTP 30s)') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 空闲时间">
          {{ formatSeconds(info?.tcpKeepaliveIdleSecs, '未开启') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 探测间隔">
          {{ formatSeconds(info?.tcpKeepaliveIntervalSecs, '未开启 (缺省 10s)') }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 最大失败次数">
          {{ info?.tcpKeepaliveCount != null ? `${info.tcpKeepaliveCount} 次` : '未开启 (缺省 3 次)' }}
        </a-descriptions-item>
      </a-descriptions>

      <a-descriptions title="监听端口" bordered :column="2" class="system-section">
        <a-descriptions-item label="HTTP (明文)">
          <StatusTag v-if="info?.http?.enabled" tone="success" dot>{{ info.http.port }}</StatusTag>
          <StatusTag v-else tone="neutral">未启用</StatusTag>
        </a-descriptions-item>
        <a-descriptions-item label="HTTPS (TLS)">
          <StatusTag v-if="info?.tls?.enabled" tone="success" dot>{{ info.tls.port }}</StatusTag>
          <StatusTag v-else tone="neutral">未启用</StatusTag>
        </a-descriptions-item>
        <a-descriptions-item label="可观测性管理端口">
          <StatusTag v-if="info?.observability?.enabled" tone="success" dot>
            {{ info.observability.port }}
          </StatusTag>
          <StatusTag v-else tone="neutral">未启用</StatusTag>
        </a-descriptions-item>
      </a-descriptions>

      <a-descriptions title="配置概览" bordered :column="2" class="system-section">
        <a-descriptions-item label="动态配置源">
          <StatusTag tone="primary">{{ info?.dynamicConfigType ?? '-' }}</StatusTag>
          <span class="muted-inline">{{ info?.dynamicConfigDetail || '-' }}</span>
        </a-descriptions-item>
        <a-descriptions-item label="服务发现动态路由">
          <StatusTag v-if="info?.dynamicRoute" tone="success" dot>已启用</StatusTag>
          <StatusTag v-else tone="neutral">未启用</StatusTag>
        </a-descriptions-item>
        <a-descriptions-item label="服务发现源">
          <a-space v-if="info?.discoveryTypes?.length" wrap>
            <StatusTag v-for="t in info.discoveryTypes" :key="t" tone="violet">{{ t }}</StatusTag>
          </a-space>
          <span v-else class="muted-inline">未配置</span>
        </a-descriptions-item>
        <a-descriptions-item label="日志">
          <StatusTag tone="neutral">{{ info?.logLevel ?? '-' }}</StatusTag>
          <StatusTag tone="info" class="inline-tag">{{ info?.logFormat ?? '-' }}</StatusTag>
        </a-descriptions-item>
      </a-descriptions>
    </a-spin>
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, ref } from 'vue';
import { systemApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { isNoOnlineNodeError } from '../../utils/runtimeErrors';
import { formatDateTimeMs } from '../../utils/dateFormat';
import type { SystemInfo } from '../../types/console';
import { useNodeChangeRefresh } from '../../composables/useNodeChangeRefresh';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import StatusTag from '../../components/StatusTag.vue';

const loading = ref(false);
const loadError = ref('');
const noOnlineNode = ref(false);
const info = ref<SystemInfo | null>(null);
// 运行时长时钟,每秒刷新一次,基于后端返回的启动时间戳计算
const now = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;

const uptimeText = computed(() => {
  if (!info.value) return '-';
  const sec = Math.max(0, Math.floor((now.value - info.value.startedAtMs) / 1000));
  const days = Math.floor(sec / 86400);
  const hours = Math.floor((sec % 86400) / 3600);
  const mins = Math.floor((sec % 3600) / 60);
  const secs = sec % 60;
  const parts: string[] = [];
  if (days > 0) parts.push(`${days} 天`);
  parts.push(`${hours} 小时`, `${mins} 分`, `${secs} 秒`);
  return parts.join(' ');
});

function formatSeconds(value: number | undefined, fallback: string): string {
  return value != null ? `${value} 秒` : fallback;
}

async function fetchInfo(): Promise<void> {
  loading.value = true;
  loadError.value = '';
  noOnlineNode.value = false;
  try {
    info.value = await systemApi.getInfo();
  } catch (error) {
    if (isNoOnlineNodeError(error)) {
      noOnlineNode.value = true;
      info.value = null;
    } else {
      loadError.value = getErrorMessage(error, '加载系统信息失败');
    }
  } finally {
    loading.value = false;
  }
}

useNodeChangeRefresh(fetchInfo);

onMounted(() => {
  void fetchInfo();
  timer = setInterval(() => {
    if (!document.hidden) {
      now.value = Date.now();
    }
  }, 1000);
});

onUnmounted(() => {
  if (timer) clearInterval(timer);
});
</script>

<style scoped>
.system-section {
  margin-top: var(--space-6);
}

.inline-tag {
  margin-left: var(--space-2);
}

.muted-inline {
  margin-left: var(--space-2);
  color: var(--color-text-tertiary);
}
</style>
