<template>
  <div>
    <a-form layout="vertical" class="readonly-form">
      <a-form-item label="服务名称">
        <span class="readonly-value mono-text">{{ record.name }}</span>
      </a-form-item>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="服务发现类型">
            <span class="readonly-value">{{ record.serviceType || 'Static' }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="服务物理端口">
            <span class="readonly-value numeric-text">{{ record.port ?? '-' }}</span>
          </a-form-item>
        </a-col>
      </a-row>
      <a-form-item label="负载均衡算法">
        <span class="readonly-value mono-text">{{ lbPolicyLabel(record.lb_policy) }}</span>
      </a-form-item>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="协议类型">
            <span class="readonly-value">{{ protocolOptionLabel(record.protocol) }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="启用 TLS 加密">
            <span class="readonly-value">{{ record.tls ? '已开启' : '未开启' }}</span>
          </a-form-item>
        </a-col>
      </a-row>

      <a-divider orientation="left" class="section-divider">健康检查配置</a-divider>
      <a-form-item label="是否启用健康检查">
        <span class="readonly-value">{{ record.health_check ? '已启用' : '未启用' }}</span>
      </a-form-item>
      <template v-if="record.health_check">
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="检查类型">
              <span class="readonly-value">{{ record.health_check.type.toUpperCase() }}</span>
            </a-form-item>
          </a-col>
          <a-col
            v-if="record.health_check.type === 'http' || record.health_check.type === 'https'"
            :xs="24"
            :sm="12"
          >
            <a-form-item label="检查路径">
              <span class="readonly-value mono-text">
                {{ record.health_check.path || '/health' }}
              </span>
            </a-form-item>
          </a-col>
        </a-row>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="探测间隔(秒)">
              <span class="readonly-value numeric-text">
                {{ record.health_check.interval_secs }}
              </span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="探测超时(毫秒)">
              <span class="readonly-value numeric-text">
                {{ record.health_check.timeout_ms }}
              </span>
            </a-form-item>
          </a-col>
        </a-row>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续成功次数">
              <span class="readonly-value numeric-text">
                {{ record.health_check.consecutive_success }}
              </span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续失败次数">
              <span class="readonly-value numeric-text">
                {{ record.health_check.consecutive_failure }}
              </span>
            </a-form-item>
          </a-col>
        </a-row>
        <a-form-item label="并发探测">
          <span class="readonly-value">{{ record.health_check.parallel ? '已开启' : '未开启' }}</span>
        </a-form-item>
      </template>

      <TimeoutDetailFields
        :timeout="record.timeout"
        enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用全局默认配置"
      />
    </a-form>

    <div class="nested-table-panel">
      <h5 class="nested-table-title">服务实例列表</h5>
      <a-table
        :dataSource="record.instances || []"
        :columns="instanceColumns"
        :pagination="false"
        :row-key="instanceRowKey"
        :scroll="{ x: 800 }"
        size="small"
        bordered
      >
        <template #bodyCell="{ column, record: instRecord }">
          <template v-if="column.key === 'ip'">
            <span class="mono-text">{{ instRecord.ip }}</span>
          </template>
          <template v-else-if="column.key === 'port' || column.key === 'weight'">
            <span class="numeric-text">{{ instRecord[column.key] }}</span>
          </template>
          <template v-else-if="column.key === 'healthy'">
            <StatusTag v-if="instRecord.healthy" tone="success" dot>Healthy</StatusTag>
            <StatusTag v-else tone="danger" dot>Unhealthy</StatusTag>
          </template>
          <template v-else-if="column.key === 'metadata'">
            <a-space v-if="instRecord.metadata && Object.keys(instRecord.metadata).length" wrap>
              <StatusTag
                v-for="(v, k) in instRecord.metadata"
                :key="k"
                tone="info"
                class="mono-text"
              >
                {{ k }}: {{ maskSensitiveValue(String(k), v) }}
              </StatusTag>
            </a-space>
            <span v-else class="muted-text">-</span>
          </template>
        </template>
      </a-table>
    </div>
  </div>
</template>

<script setup lang="ts">
import type { ServiceInstanceSummary, ServiceSummary } from '../../../types/console';
import StatusTag from '../../../components/StatusTag.vue';
import TimeoutDetailFields from '../../../components/TimeoutDetailFields.vue';
import { maskSensitiveValue } from '../../../utils/sensitiveMask';

defineProps<{
  record: ServiceSummary;
}>();

const LB_POLICY_LABELS: Record<string, string> = {
  round_robin: 'round_robin (普通轮询)',
  random: 'random (普通随机)',
  weighted_round_robin: 'weighted_round_robin (加权轮询)',
  weighted_random: 'weighted_random (加权随机)',
  least_connections: 'least_connections (最小连接数)',
  p2c: 'p2c (二次随机选择)',
};

const PROTOCOL_OPTION_LABELS: Record<string, string> = {
  http: 'http (HTTP/1.1 协议)',
  h2: 'h2 (HTTP/2 协议)',
  websocket: 'websocket (WebSocket 协议)',
};

const instanceColumns = [
  { title: '实例 IP', dataIndex: 'ip', key: 'ip' },
  { title: '端口', dataIndex: 'port', key: 'port', width: 90, align: 'right' },
  { title: '权重', dataIndex: 'weight', key: 'weight', width: 90, align: 'right' },
  { title: '健康状态', dataIndex: 'healthy', key: 'healthy', width: 110 },
  { title: '协议', dataIndex: 'protocol', key: 'protocol', width: 100 },
  { title: '元数据', dataIndex: 'metadata', key: 'metadata' },
];

function lbPolicyLabel(policy?: string): string {
  const value = policy || 'round_robin';
  return LB_POLICY_LABELS[value] ?? value;
}

function protocolOptionLabel(protocol?: string): string {
  const value = protocol || 'http';
  return PROTOCOL_OPTION_LABELS[value] ?? value;
}

// 同一服务下不同实例可能共享 IP 而端口不同，组合 IP、端口与索引构造稳定行键
function instanceRowKey(record: ServiceInstanceSummary, index?: number): string {
  return `${record.ip}:${record.port}:${index ?? 0}`;
}
</script>
