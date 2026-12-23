<template>
  <AppDrawer
    :open="open"
    :title="node ? `节点详情：${node.nodeId}` : '节点详情'"
    size="lg"
    @close="emit('close')"
  >
    <template v-if="node">
      <div class="detail-section">
        <div class="section-title">基础与心跳信息</div>
        <a-descriptions bordered :column="2" size="small">
          <a-descriptions-item label="节点标识">
            <span class="mono-text">{{ node.nodeId }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="在线状态">
            <StatusTag :tone="node.online ? 'success' : 'neutral'" :dot="node.online">
              {{ node.online ? '在线' : '离线' }}
            </StatusTag>
          </a-descriptions-item>
          <a-descriptions-item label="内部观测地址" :span="2">
            <div class="inline-copy">
              <span class="mono-text break-all">{{ node.apiUrl }}</span>
              <CopyButton :text="node.apiUrl" tooltip="复制观测地址" />
            </div>
          </a-descriptions-item>
          <a-descriptions-item label="网关版本">
            <span class="mono-text">{{ node.version || '-' }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="配置收敛状态">
            <StatusTag :tone="syncMeta.tone" :dot="syncMeta.dot">
              {{ syncMeta.label }}
            </StatusTag>
          </a-descriptions-item>
          <a-descriptions-item label="启动时间">
            <span class="mono-text">{{ formatDateTimeSeconds(node.startedAt) }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="运行时长">
            <span>{{ formatNodeUptime(node.startedAt, nowMs) }}</span>
          </a-descriptions-item>
          <a-descriptions-item label="最近心跳" :span="2">
            <span class="mono-text">{{ formatDateTimeSeconds(node.lastHeartbeatAt) }}</span>
            <span class="muted-inline">（{{ formatHeartbeatAge(node.lastHeartbeatAt, nowMs) }}）</span>
          </a-descriptions-item>
        </a-descriptions>
      </div>

      <div v-if="metadataPairs.length > 0" class="detail-section">
        <div class="section-title">上报元数据</div>
        <a-descriptions bordered :column="2" size="small">
          <a-descriptions-item
            v-for="item in metadataPairs"
            :key="item.key"
            :label="item.key"
          >
            <span class="mono-text break-all">{{ item.value || '-' }}</span>
          </a-descriptions-item>
        </a-descriptions>
      </div>

      <div class="detail-section">
        <div class="section-title">动态配置生效状态</div>
        <a-alert
          v-if="!node.online"
          type="info"
          show-icon
          message="当前节点离线，暂无法拉取实时配置生效状态"
        />
        <a-alert
          v-else-if="node.configError"
          type="error"
          show-icon
          message="拉取配置生效状态失败"
          :description="node.configError"
        />
        <template v-else-if="node.configStatus">
          <a-alert
            v-if="node.configStatus.lastFailure"
            type="error"
            show-icon
            class="failure-alert"
            message="最近一次配置发布失败（旧代际仍继续服务）"
            :description="formatApplyFailure(node.configStatus.lastFailure)"
          />

          <a-descriptions bordered :column="2" size="small">
            <a-descriptions-item label="发布状态">
              <StatusTag :tone="applyStateTone">
                {{ stateLabel(node.configStatus.state) }}
              </StatusTag>
            </a-descriptions-item>
            <a-descriptions-item label="生命周期">
              <span class="mono-text">{{ node.configStatus.lifecycle || '-' }}</span>
            </a-descriptions-item>
            <a-descriptions-item label="当前代际 / 生效修订">
              <span class="mono-text">
                Gen {{ node.configStatus.activeGeneration }} / Rev {{ node.configStatus.activeRevision }}
              </span>
            </a-descriptions-item>
            <a-descriptions-item label="目标修订">
              <span class="mono-text">
                {{ node.configStatus.desiredRevision != null ? `Rev ${node.configStatus.desiredRevision}` : '-' }}
              </span>
            </a-descriptions-item>
            <a-descriptions-item label="生效路由数">
              <span class="mono-text">{{ node.configStatus.activeRoutesCount }}</span>
            </a-descriptions-item>
            <a-descriptions-item label="累计失败次数">
              <span class="mono-text">{{ node.configStatus.failureCount }}</span>
            </a-descriptions-item>
            <a-descriptions-item label="最后成功发布" :span="2">
              <span v-if="node.configStatus.lastSuccessRevision != null" class="mono-text">
                Rev {{ node.configStatus.lastSuccessRevision }} / Gen {{ node.configStatus.lastSuccessGeneration ?? '-' }}
                （{{ formatDateTimeMs(node.configStatus.lastSuccessAtMs) }}）
              </span>
              <span v-else class="muted-text">尚未完成首次成功发布</span>
            </a-descriptions-item>
            <a-descriptions-item
              v-if="node.configStatus.pendingDimensions?.length"
              label="待收敛维度"
              :span="2"
            >
              <a-space wrap :size="6">
                <StatusTag
                  v-for="dim in node.configStatus.pendingDimensions"
                  :key="dim"
                  tone="warning"
                >
                  {{ dim }}
                </StatusTag>
              </a-space>
            </a-descriptions-item>
          </a-descriptions>

          <div
            v-if="node.configStatus.lastFailure?.entities?.length"
            class="nested-table-block"
          >
            <div class="nested-title">失败实体明细</div>
            <a-table
              :columns="failureEntityColumns"
              :data-source="node.configStatus.lastFailure.entities"
              :pagination="false"
              row-key="entityId"
              size="small"
            >
              <template #bodyCell="{ column, record }">
                <template v-if="column.key === 'entityId'">
                  <span class="mono-text">{{ record.entityId }}</span>
                </template>
                <template v-else-if="column.key === 'detail'">
                  <span class="mono-text break-all">{{ record.detail || '-' }}</span>
                </template>
              </template>
            </a-table>
          </div>

          <div
            v-if="node.configStatus.activeStaticSites?.length"
            class="nested-table-block"
          >
            <div class="nested-title">已生效静态站点</div>
            <a-table
              :columns="staticSiteColumns"
              :data-source="node.configStatus.activeStaticSites"
              :pagination="false"
              row-key="id"
              size="small"
            >
              <template #bodyCell="{ column, record }">
                <template v-if="column.key === 'id'">
                  <span class="mono-text">{{ record.id }}</span>
                </template>
                <template v-else-if="column.key === 'configuredRoot'">
                  <span class="mono-text break-all">{{ record.configuredRoot }}</span>
                </template>
                <template v-else-if="column.key === 'resolvedRoot'">
                  <span class="mono-text break-all">{{ record.resolvedRoot }}</span>
                </template>
              </template>
            </a-table>
          </div>
        </template>
        <a-empty v-else description="暂无配置生效状态数据" />
      </div>
    </template>

    <template #footer>
      <div class="drawer-footer-right">
        <a-button @click="emit('close')">关闭</a-button>
      </div>
    </template>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import CopyButton from '../../../components/CopyButton.vue';
import StatusTag from '../../../components/StatusTag.vue';
import type { ClusterNodeOverviewItem } from '../../../types/console';
import {
  formatHeartbeatAge,
  formatNodeUptime,
  parseNodeMetadata,
  syncStateMeta,
} from '../../../utils/clusterNodes';
import { formatApplyFailure, stateLabel } from '../../../utils/configStatus';
import { formatDateTimeMs, formatDateTimeSeconds } from '../../../utils/dateFormat';

const props = defineProps<{
  open: boolean;
  node: ClusterNodeOverviewItem | null;
  nowMs: number;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
}>();

const syncMeta = computed(() =>
  props.node
    ? syncStateMeta(props.node.configSyncState)
    : { label: '-', tone: 'neutral' as const, dot: false }
);

const metadataPairs = computed(() => (props.node ? parseNodeMetadata(props.node.metadata) : []));

const applyStateTone = computed(() => {
  const st = props.node?.configStatus?.state;
  if (st === 'applied') return 'success';
  if (st === 'failed') return 'danger';
  if (st === 'pending' || st === 'publishing' || st === 'starting' || st === 'draining') {
    return 'warning';
  }
  return 'neutral';
});

const failureEntityColumns = [
  { title: '类型', dataIndex: 'entityType', key: 'entityType', width: 100 },
  { title: '实体 ID', key: 'entityId', width: 140 },
  { title: '原因', dataIndex: 'reason', key: 'reason' },
  { title: '配置值', key: 'detail', width: 180 },
];

const staticSiteColumns = [
  { title: '站点 ID', key: 'id', width: 140 },
  { title: '配置路径', key: 'configuredRoot' },
  { title: '规范路径', key: 'resolvedRoot' },
];
</script>

<style scoped>
.detail-section + .detail-section {
  margin-top: var(--space-5);
}

.section-title {
  margin-bottom: var(--space-2);
  font-size: var(--font-size-sm);
  font-weight: 600;
  color: var(--color-text-primary);
}

.failure-alert {
  margin-bottom: var(--space-3);
}

.nested-table-block {
  margin-top: var(--space-4);
}

.nested-title {
  margin-bottom: var(--space-2);
  font-size: var(--font-size-xs);
  font-weight: 600;
  color: var(--color-text-secondary);
}

.inline-copy {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
}

.mono-text {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}

.muted-inline {
  margin-left: var(--space-1);
  color: var(--color-text-tertiary);
}

.muted-text {
  color: var(--color-text-tertiary);
}

.break-all {
  word-break: break-all;
}

.drawer-footer-right {
  display: flex;
  justify-content: flex-end;
  width: 100%;
}
</style>
