<template>
  <div>
    <PageHeader title="系统设置">
      <template #extra>
        <RefreshButton :loading="loading" @click="fetchInfo" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchInfo" />
    <a-spin v-else :spinning="loading">
      <a-descriptions title="网关基本信息" bordered :column="2">
        <a-descriptions-item label="系统版本">
          {{ info?.version ?? '-' }}
          <a-tag v-if="info?.buildProfile" :color="info.buildProfile === 'release' ? 'green' : 'orange'" style="margin-left: 8px">
            {{ info.buildProfile }}
          </a-tag>
        </a-descriptions-item>
        <a-descriptions-item label="启动时间">
          {{ info ? formatTime(info.startedAtMs) : '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="运行时长">
          {{ info ? uptimeText : '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="Pingora 线程数">
          {{ info?.pingoraThreads ?? '-' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局建连超时">
          {{ info?.connectTimeoutSecs != null ? info.connectTimeoutSecs + ' 秒' : '默认 5 秒' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局读超时">
          {{ info?.readTimeoutSecs != null ? info.readTimeoutSecs + ' 秒' : '默认 (HTTP 30s / WS 300s)' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局写超时">
          {{ info?.writeTimeoutSecs != null ? info.writeTimeoutSecs + ' 秒' : '默认 (HTTP 30s / WS 300s)' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局空闲超时">
          {{ info?.idleTimeoutSecs != null ? info.idleTimeoutSecs + ' 秒' : '默认 (HTTP 30s)' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 空闲时间">
          {{ info?.tcpKeepaliveIdleSecs != null ? info.tcpKeepaliveIdleSecs + ' 秒' : '未开启' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 探测间隔">
          {{ info?.tcpKeepaliveIntervalSecs != null ? info.tcpKeepaliveIntervalSecs + ' 秒' : '未开启 (缺省 10s)' }}
        </a-descriptions-item>
        <a-descriptions-item label="全局 TCP Keepalive 最大失败次数">
          {{ info?.tcpKeepaliveCount != null ? info.tcpKeepaliveCount + ' 次' : '未开启 (缺省 3次)' }}
        </a-descriptions-item>
      </a-descriptions>

      <a-descriptions title="监听端口" bordered :column="2" style="margin-top: 24px">
        <a-descriptions-item label="HTTP (明文)">
          <a-tag v-if="info?.http?.enabled" color="green">{{ info.http.port }}</a-tag>
          <a-tag v-else color="default">未启用</a-tag>
        </a-descriptions-item>
        <a-descriptions-item label="HTTPS (TLS)">
          <a-tag v-if="info?.tls?.enabled" color="green">{{ info.tls.port }}</a-tag>
          <a-tag v-else color="default">未启用</a-tag>
        </a-descriptions-item>
        <a-descriptions-item label="可观测性管理端口">
          <a-tag v-if="info?.observability?.enabled" color="green">{{ info.observability.port }}</a-tag>
          <a-tag v-else color="default">未启用</a-tag>
        </a-descriptions-item>
      </a-descriptions>

      <a-descriptions title="配置概览" bordered :column="2" style="margin-top: 24px">
        <a-descriptions-item label="动态配置源">
          <a-tag color="geekblue">{{ info?.dynamicConfigType ?? '-' }}</a-tag>
          <span style="margin-left: 8px; color: rgba(0, 0, 0, 0.45)">
            {{ info?.dynamicConfigDetail }}
          </span>
        </a-descriptions-item>
        <a-descriptions-item label="服务发现动态路由">
          <a-tag v-if="info?.dynamicRoute" color="green">已启用</a-tag>
          <a-tag v-else color="default">未启用</a-tag>
        </a-descriptions-item>
        <a-descriptions-item label="服务发现源">
          <a-space v-if="info?.discoveryTypes?.length">
            <a-tag v-for="t in info.discoveryTypes" :key="t" color="purple">{{ t }}</a-tag>
          </a-space>
          <span v-else style="color: rgba(0, 0, 0, 0.45)">未配置</span>
        </a-descriptions-item>
        <a-descriptions-item label="日志">
          <a-tag>{{ info?.logLevel ?? '-' }}</a-tag>
          <a-tag style="margin-left: 4px">{{ info?.logFormat ?? '-' }}</a-tag>
        </a-descriptions-item>
      </a-descriptions>
    </a-spin>
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, ref } from 'vue';
import { systemApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { SystemInfo } from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const loading = ref(false);
const loadError = ref('');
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

function formatTime(ms: number): string {
  return new Date(ms).toLocaleString('zh-CN', { hour12: false });
}

async function fetchInfo() {
  loading.value = true;
  loadError.value = '';
  try {
    info.value = await systemApi.getInfo();
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载系统信息失败');
  } finally {
    loading.value = false;
  }
}

onMounted(() => {
  fetchInfo();
  timer = setInterval(() => {
    now.value = Date.now();
  }, 1000);
});

onUnmounted(() => {
  if (timer) clearInterval(timer);
});
</script>
