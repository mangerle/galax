<template>
  <div class="tap-page">
    <a-card :bordered="false" class="filter-card">
      <div class="toolbar">
        <div class="toolbar-left">
          <a-select
            v-model:value="selectedNodeId"
            placeholder="选择在线网关节点（默认最新节点）"
            allow-clear
            style="width: 220px"
            :disabled="streaming"
          >
            <a-select-option
              v-for="node in onlineNodes"
              :key="node.nodeId"
              :value="node.nodeId"
            >
              {{ node.nodeId }}
            </a-select-option>
          </a-select>

          <a-input
            v-model:value="filters.route"
            placeholder="路由 ID"
            allow-clear
            style="width: 150px"
            :disabled="streaming"
          />

          <a-select
            v-model:value="filters.method"
            placeholder="HTTP 方法"
            allow-clear
            style="width: 120px"
            :disabled="streaming"
          >
            <a-select-option v-for="m in methods" :key="m" :value="m">{{ m }}</a-select-option>
          </a-select>

          <a-input-number
            v-model:value="filters.statusMin"
            placeholder="最小状态码"
            :min="100"
            :max="599"
            style="width: 130px"
            :disabled="streaming"
          />

          <a-input
            v-model:value="filters.header"
            placeholder="Header 过滤 (如 x-tenant=vip)"
            allow-clear
            style="width: 210px"
            :disabled="streaming"
          />
        </div>

        <a-space>
          <a-button
            v-if="!streaming"
            type="primary"
            :loading="connecting"
            @click="startTap"
          >
            开始透视
          </a-button>
          <a-button v-else danger @click="stopTap">停止透视</a-button>
          <a-button v-if="streaming" @click="paused = !paused">
            {{ paused ? '恢复滚屏' : '暂停滚屏' }}
          </a-button>
          <a-button @click="clearEvents">清空</a-button>
        </a-space>
      </div>

      <div class="status-bar">
        <a-tag :color="streaming ? 'processing' : 'default'">
          {{ streaming ? (paused ? '已连接（已暂停刷新）' : '实时监听中') : '未连接' }}
        </a-tag>
        <span class="hint-text">
          已捕获 {{ events.length }} 条（最多保留 300 条）；未开启透视时网关数据面零额外开销。
        </span>
      </div>
    </a-card>

    <a-card :bordered="false" class="table-card">
      <a-table
        :data-source="events"
        :columns="columns"
        :pagination="{ pageSize: 20, showSizeChanger: false }"
        row-key="_uid"
        size="small"
        :custom-row="customRow"
      >
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'timestamp'">
            <span class="mono">{{ formatTime(record.timestampMs) }}</span>
          </template>
          <template v-else-if="column.key === 'status'">
            <a-tag :color="statusColor(record.status)">{{ record.status }}</a-tag>
          </template>
          <template v-else-if="column.key === 'request'">
            <a-tag color="blue">{{ record.method }}</a-tag>
            <span class="mono">{{ record.uri }}</span>
          </template>
          <template v-else-if="column.key === 'route'">
            <span>{{ record.routeId || '-' }}</span>
          </template>
          <template v-else-if="column.key === 'totalUs'">
            <span class="mono">{{ formatUs(record.totalUs) }}</span>
          </template>
          <template v-else-if="column.key === 'waterfall'">
            <div class="mini-waterfall">
              <div
                class="wf-seg wf-route"
                :style="{ width: segPct(record.routeMatchUs, record.totalUs) }"
                :title="`路由匹配: ${formatUs(record.routeMatchUs)}`"
              />
              <div
                class="wf-seg wf-plugin"
                :style="{ width: segPct(sumPluginsUs(record.plugins), record.totalUs) }"
                :title="`插件总计: ${formatUs(sumPluginsUs(record.plugins))}`"
              />
              <div
                class="wf-seg wf-upstream"
                :style="{ width: segPct((record.upstreamConnectUs ?? 0) + (record.upstreamTtfbUs ?? 0), record.totalUs) }"
                :title="`上游建连+TTFB: ${formatUs((record.upstreamConnectUs ?? 0) + (record.upstreamTtfbUs ?? 0))}`"
              />
            </div>
          </template>
        </template>
      </a-table>
    </a-card>

    <a-drawer
      v-model:open="detailVisible"
      title="请求透视与微秒级耗时瀑布图"
      :width="640"
    >
      <template v-if="activeEvent">
        <a-descriptions :column="2" bordered size="small">
          <a-descriptions-item label="方法与路径" :span="2">
            <a-tag color="blue">{{ activeEvent.method }}</a-tag>
            <span class="mono">{{ activeEvent.uri }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="状态码">
            <a-tag :color="statusColor(activeEvent.status)">{{ activeEvent.status }}</a-tag>
          </a-descriptions-item>
          <a-descriptions-item label="总耗时">
            <span class="mono">{{ formatUs(activeEvent.totalUs) }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="命中路由">{{ activeEvent.routeId || '-' }}</a-descriptions-item>
          <a-descriptions-item label="客户端 IP">{{ activeEvent.clientIp || '-' }}</a-descriptions-item>
          <a-descriptions-item label="上游服务">{{ activeEvent.upstreamService || '-' }}</a-descriptions-item>
          <a-descriptions-item label="短路插件">{{ activeEvent.shortCircuitPlugin || '-' }}</a-descriptions-item>
          <a-descriptions-item label="目标上游" :span="2">
            <span class="mono">{{ activeEvent.upstreamPeer || '-' }}</span>
          </a-descriptions-item>
        </a-descriptions>

        <h4 class="section-title">微秒级分段耗时瀑布图</h4>
        <div class="waterfall-list">
          <div class="wf-row">
            <span class="wf-label">路由匹配</span>
            <div class="wf-bar-wrap">
              <div
                class="wf-bar wf-route"
                :style="{ width: segPct(activeEvent.routeMatchUs, activeEvent.totalUs) }"
              />
            </div>
            <span class="wf-val mono">{{ formatUs(activeEvent.routeMatchUs) }}</span>
          </div>

          <div
            v-for="(p, idx) in activeEvent.plugins"
            :key="`${p.name}-${p.phase}-${idx}`"
            class="wf-row"
          >
            <span class="wf-label" :title="`${p.name} (${p.phase})`">插件: {{ p.name }}</span>
            <div class="wf-bar-wrap">
              <div
                class="wf-bar wf-plugin"
                :style="{ width: segPct(p.durationUs, activeEvent.totalUs) }"
              />
            </div>
            <span class="wf-val mono">{{ formatUs(p.durationUs) }}</span>
          </div>

          <div class="wf-row">
            <span class="wf-label">上游建连</span>
            <div class="wf-bar-wrap">
              <div
                class="wf-bar wf-connect"
                :style="{ width: segPct(activeEvent.upstreamConnectUs ?? 0, activeEvent.totalUs) }"
              />
            </div>
            <span class="wf-val mono">{{ formatUs(activeEvent.upstreamConnectUs ?? 0) }}</span>
          </div>

          <div class="wf-row">
            <span class="wf-label">上游 TTFB</span>
            <div class="wf-bar-wrap">
              <div
                class="wf-bar wf-upstream"
                :style="{ width: segPct(activeEvent.upstreamTtfbUs ?? 0, activeEvent.totalUs) }"
              />
            </div>
            <span class="wf-val mono">{{ formatUs(activeEvent.upstreamTtfbUs ?? 0) }}</span>
          </div>
        </div>

        <h4 class="section-title">脱敏请求头明细</h4>
        <a-table
          :data-source="activeEvent.requestHeaders"
          :columns="headerColumns"
          :pagination="false"
          size="small"
          row-key="0"
        >
          <template #bodyCell="{ column, record }">
            <span v-if="column.key === 'name'" class="mono">{{ record[0] }}</span>
            <span v-else class="mono">{{ record[1] }}</span>
          </template>
        </a-table>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { computed, onUnmounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { isConcreteNodeId, useNodeStore } from '../../stores/node';
import { handleUnauthorizedResponse } from '../../utils/request';

/** 与后端 `galax_common::tap::TapPluginTiming`（camelCase 扁平契约）严格对齐。 */
interface TapPluginTiming {
  name: string;
  phase: string;
  durationUs: number;
}

/** 与后端 `galax_common::tap::TapEvent`（camelCase 扁平契约）严格对齐。 */
interface TapEventItem {
  _uid: number;
  timestampMs: number;
  requestId: string;
  method: string;
  uri: string;
  host: string;
  clientIp: string;
  routeId: string;
  upstreamService: string;
  upstreamPeer?: string;
  status: number;
  shortCircuitPlugin?: string;
  routeMatchUs: number;
  plugins: TapPluginTiming[];
  upstreamConnectUs?: number;
  upstreamTtfbUs?: number;
  totalUs: number;
  requestHeaders: [string, string][];
}

const MAX_EVENTS = 300;
const methods = ['GET', 'POST', 'PUT', 'DELETE', 'PATCH', 'OPTIONS', 'HEAD'];

const nodeStore = useNodeStore();
const onlineNodes = computed(() => nodeStore.nodes.filter((n) => n.online));
const selectedNodeId = ref<string | undefined>(
  isConcreteNodeId(nodeStore.selectedNodeId) ? nodeStore.selectedNodeId : undefined
);

const filters = reactive<{
  route: string;
  method: string | undefined;
  statusMin: number | null;
  header: string;
}>({
  route: '',
  method: undefined,
  statusMin: null,
  header: '',
});

const streaming = ref(false);
const connecting = ref(false);
const paused = ref(false);
const events = ref<TapEventItem[]>([]);
const detailVisible = ref(false);
const activeEvent = ref<TapEventItem | null>(null);

let abortController: AbortController | null = null;
let seqCounter = 0;

const columns = [
  { title: '时间', key: 'timestamp', width: 105 },
  { title: '状态', key: 'status', width: 75 },
  { title: '请求', key: 'request', ellipsis: true },
  { title: '路由', key: 'route', width: 150, ellipsis: true },
  { title: '总耗时', key: 'totalUs', width: 95 },
  { title: '耗时分布（路由 / 插件 / 上游）', key: 'waterfall', width: 200 },
];

const headerColumns = [
  { title: 'Header', key: 'name', width: 200 },
  { title: '值（已脱敏）', key: 'value' },
];

function customRow(record: TapEventItem) {
  return {
    style: { cursor: 'pointer' },
    onClick: () => {
      activeEvent.value = record;
      detailVisible.value = true;
    },
  };
}

function formatTime(tsMs: number): string {
  const d = new Date(tsMs);
  return `${d.toTimeString().slice(0, 8)}.${String(d.getMilliseconds()).padStart(3, '0')}`;
}

function formatUs(us: number): string {
  if (us >= 1000) {
    return `${(us / 1000).toFixed(2)} ms`;
  }
  return `${us} us`;
}

function sumPluginsUs(plugins: TapPluginTiming[]): number {
  return plugins.reduce((acc, item) => acc + (item.durationUs || 0), 0);
}

function segPct(part: number, total: number): string {
  if (!total || total <= 0 || part <= 0) return '0%';
  const pct = Math.max(2, Math.min(100, (part / total) * 100));
  return `${pct.toFixed(1)}%`;
}

function statusColor(code: number): string {
  if (code >= 500) return 'error';
  if (code >= 400) return 'warning';
  if (code >= 300) return 'blue';
  return 'success';
}

function clearEvents(): void {
  events.value = [];
}

function stopTap(): void {
  if (abortController) {
    abortController.abort();
    abortController = null;
  }
  streaming.value = false;
  connecting.value = false;
  paused.value = false;
}

async function startTap(): Promise<void> {
  stopTap();
  const token = localStorage.getItem('token') || '';
  if (!token) {
    message.error('登录状态已失效，请重新登录');
    return;
  }

  const params = new URLSearchParams();
  if (selectedNodeId.value) params.set('node_id', selectedNodeId.value);
  if (filters.route.trim()) params.set('route', filters.route.trim());
  if (filters.method) params.set('method', filters.method);
  if (filters.statusMin !== null && filters.statusMin !== undefined) {
    params.set('status_min', String(filters.statusMin));
  }
  if (filters.header.trim()) params.set('header', filters.header.trim());

  const url = `/api/traffic/tap${params.toString() ? `?${params.toString()}` : ''}`;
  abortController = new AbortController();
  connecting.value = true;

  try {
    const resp = await fetch(url, {
      method: 'GET',
      headers: {
        Authorization: `Bearer ${token}`,
        Accept: 'text/event-stream',
      },
      signal: abortController.signal,
    });
    if (resp.status === 401) {
      handleUnauthorizedResponse();
      throw new Error('登录状态已失效，请重新登录');
    }
    if (!resp.ok || !resp.body) {
      const text = await resp.text().catch(() => '');
      throw new Error(text || `HTTP ${resp.status}`);
    }

    connecting.value = false;
    streaming.value = true;
    const reader = resp.body.getReader();
    const decoder = new TextDecoder('utf-8');
    let buffer = '';

    while (streaming.value) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      const blocks = buffer.split('\n\n');
      buffer = blocks.pop() || '';
      for (const block of blocks) {
        const dataLines = block
          .split('\n')
          .filter((line) => line.startsWith('data:'))
          .map((line) => line.slice(5).trim());
        if (dataLines.length === 0) continue;
        const payload = dataLines.join('\n');
        try {
          const parsed = JSON.parse(payload) as Omit<TapEventItem, '_uid'>;
          if (!paused.value) {
            seqCounter += 1;
            const next: TapEventItem = { ...parsed, _uid: seqCounter };
            events.value = [next, ...events.value].slice(0, MAX_EVENTS);
          }
        } catch {
          // 忽略心跳注释或非 JSON 帧
        }
      }
    }
  } catch (error) {
    if ((error as { name?: string })?.name !== 'AbortError') {
      message.error(`实时流量透视连接中断: ${(error as Error).message}`);
    }
  } finally {
    stopTap();
  }
}

onUnmounted(() => {
  stopTap();
});
</script>

<style scoped>
.tap-page {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.toolbar {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  gap: 12px;
  align-items: center;
}

.toolbar-left {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  align-items: center;
}

.status-bar {
  margin-top: 12px;
  display: flex;
  align-items: center;
  gap: 10px;
}

.hint-text {
  color: rgba(0, 0, 0, 0.55);
  font-size: 13px;
}

.mono {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
}

.mini-waterfall {
  display: flex;
  height: 10px;
  width: 100%;
  background: #f0f2f5;
  border-radius: 4px;
  overflow: hidden;
  gap: 1px;
}

.wf-seg {
  height: 100%;
}

.wf-route {
  background: #1677ff;
}

.wf-plugin {
  background: #fa8c16;
}

.wf-connect {
  background: #722ed1;
}

.wf-upstream {
  background: #52c41a;
}

.section-title {
  margin: 18px 0 10px;
  font-weight: 600;
}

.waterfall-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.wf-row {
  display: grid;
  grid-template-columns: 150px 1fr 90px;
  align-items: center;
  gap: 10px;
}

.wf-label {
  font-size: 13px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.wf-bar-wrap {
  height: 12px;
  background: #f5f5f5;
  border-radius: 4px;
  overflow: hidden;
}

.wf-bar {
  height: 100%;
  border-radius: 4px;
}

.wf-val {
  text-align: right;
}
</style>
