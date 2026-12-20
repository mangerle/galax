<template>
  <a-form layout="vertical" class="readonly-form">
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="启用状态">
          <StatusTag
            :tone="record.enabled !== false ? 'success' : 'neutral'"
            :dot="record.enabled !== false"
          >
            {{ record.enabled !== false ? '已启用' : '已停用' }}
          </StatusTag>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="运行状态">
          <StatusTag v-if="record.enabled === false" tone="neutral">已停用</StatusTag>
          <a-tooltip
            v-else
            :title="
              record.active
                ? '当前查询节点的运行态已加载该服务来源'
                : '配置已保存，当前节点运行态尚未加载（可能正在热更新，稍后自动刷新）'
            "
          >
            <StatusTag :tone="record.active ? 'success' : 'warning'" dot>
              {{ record.active ? '已生效' : '未生效' }}
            </StatusTag>
          </a-tooltip>
        </a-form-item>
      </a-col>
    </a-row>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="来源类型">
          <span class="readonly-value">{{ typeLabel }}</span>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="来源 ID">
          <span class="readonly-value mono-text">{{ record.id }}</span>
        </a-form-item>
      </a-col>
    </a-row>

    <template v-if="record.type === 'Nacos'">
      <a-form-item label="服务器地址">
        <span class="readonly-value mono-text">{{ detail.nacosConfig.server_addr || '-' }}</span>
      </a-form-item>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="命名空间 (namespace)">
            <span class="readonly-value mono-text">
              {{ detail.nacosConfig.namespace || 'public（默认）' }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="分组 (group)">
            <span class="readonly-value mono-text">
              {{ detail.nacosConfig.group || 'DEFAULT_GROUP（默认）' }}
            </span>
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="用户名">
            <span class="readonly-value">{{ usernameSummary }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="密码">
            <span class="readonly-value">{{ passwordSummary }}</span>
          </a-form-item>
        </a-col>
      </a-row>
    </template>

    <template v-else-if="record.type === 'Eureka'">
      <a-form-item label="服务器 URL">
        <a-space v-if="eurekaUrls.length > 0" size="small" wrap>
          <StatusTag
            v-for="(url, index) in eurekaUrls"
            :key="index"
            tone="primary"
            class="mono-text"
          >
            {{ url }}
          </StatusTag>
        </a-space>
        <span v-else class="readonly-value muted-text">未配置服务器 URL</span>
      </a-form-item>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="8">
          <a-form-item label="刷新周期 (秒)">
            <span class="readonly-value numeric-text">
              {{ detail.eurekaConfig.refresh_interval_secs }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="用户名">
            <span class="readonly-value">{{ usernameSummary }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="密码">
            <span class="readonly-value">{{ passwordSummary }}</span>
          </a-form-item>
        </a-col>
      </a-row>
    </template>

    <template v-else-if="record.type === 'Kubernetes'">
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="API Server">
            <span class="readonly-value mono-text">
              {{ detail.kubernetesConfig.api_server || 'In-Cluster 自动发现' }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="命名空间">
            <span class="readonly-value mono-text">
              {{ detail.kubernetesConfig.namespace || '全集群 (*)' }}
            </span>
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="8">
          <a-form-item label="标签选择器">
            <span class="readonly-value mono-text">
              {{ detail.kubernetesConfig.label_selector || '-' }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="刷新周期 (秒)">
            <span class="readonly-value numeric-text">
              {{ detail.kubernetesConfig.refresh_interval_secs }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="跳过 TLS 校验">
            <span class="readonly-value">
              {{ detail.kubernetesConfig.insecure_skip_tls_verify ? '是' : '否' }}
            </span>
          </a-form-item>
        </a-col>
      </a-row>
    </template>

    <template v-else-if="record.type === 'Dns'">
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="服务名">
            <span class="readonly-value mono-text">{{ detail.dnsConfig.service_name || '-' }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="域名">
            <span class="readonly-value mono-text">{{ detail.dnsConfig.domain || '-' }}</span>
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="8">
          <a-form-item label="端口">
            <span class="readonly-value numeric-text">
              {{ detail.dnsConfig.port ?? '自动 (80/443)' }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="解析间隔 (秒)">
            <span class="readonly-value numeric-text">
              {{ detail.dnsConfig.resolve_interval_secs }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="IP 版本">
            <span class="readonly-value">{{ ipVersionLabel }}</span>
          </a-form-item>
        </a-col>
      </a-row>
    </template>

    <template v-else>
      <a-form-item label="服务列表">
        <div v-if="staticServices.length === 0" class="readonly-value muted-text">
          暂无静态服务配置
        </div>
        <div
          v-for="service in staticServices"
          :key="service.name || 'unnamed'"
          class="static-service-block"
        >
          <h6 class="detail-block-title">{{ service.name || '（未命名服务）' }}</h6>
          <a-table
            :dataSource="service.instances"
            :columns="instanceColumns"
            :pagination="false"
            :row-key="instanceRowKey"
            :scroll="{ x: 560 }"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record: instance }">
              <template v-if="column.key === 'ip'">
                <span class="mono-text">{{ instance.ip || '-' }}</span>
              </template>
              <template v-else-if="column.key === 'port'">
                <span class="numeric-text">{{ instance.port ?? '-' }}</span>
              </template>
              <template v-else-if="column.key === 'weight'">
                <span class="numeric-text">{{ instance.weight }}</span>
              </template>
              <template v-else-if="column.key === 'metadata'">
                <a-space v-if="instance.metadata.length > 0" size="small" wrap>
                  <StatusTag
                    v-for="(meta, index) in instance.metadata"
                    :key="index"
                    tone="info"
                    class="mono-text"
                  >
                    {{ meta.key }}: {{ maskSensitiveValue(meta.key, meta.value) }}
                  </StatusTag>
                </a-space>
                <span v-else class="muted-text">-</span>
              </template>
            </template>
            <template #emptyText>
              <span class="empty-text">无实例</span>
            </template>
          </a-table>
        </div>
      </a-form-item>
    </template>
  </a-form>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import type { DiscoverySourceSummary } from '../../../types/console';
import StatusTag from '../../../components/StatusTag.vue';
import { maskSensitiveValue } from '../../../utils/sensitiveMask';
import { hydrateDiscoveryForm } from './discoveryFormTypes';

const props = defineProps<{
  record: DiscoverySourceSummary;
}>();

const TYPE_LABELS: Record<DiscoverySourceSummary['type'], string> = {
  Static: '静态 (Static)',
  Nacos: 'Nacos',
  Eureka: 'Eureka',
  Dns: 'DNS',
  Kubernetes: 'Kubernetes (EndpointSlice)',
};

const instanceColumns = [
  { title: '实例 IP', dataIndex: 'ip', key: 'ip' },
  { title: '端口', dataIndex: 'port', key: 'port', width: 90, align: 'right' },
  { title: '权重', dataIndex: 'weight', key: 'weight', width: 90, align: 'right' },
  { title: '元数据', dataIndex: 'metadata', key: 'metadata' },
];

const detail = computed(() => hydrateDiscoveryForm(props.record));
const config = computed(() => (props.record.config ?? {}) as Record<string, unknown>);

const typeLabel = computed(() => TYPE_LABELS[props.record.type] ?? props.record.type);

const staticServices = computed(() =>
  detail.value.staticConfig.services.filter(
    (service) =>
      Boolean(service.name) ||
      service.instances.some((instance) => Boolean(instance.ip) || instance.port != null)
  )
);

const usernameSummary = computed(() => {
  const username = config.value.username;
  return typeof username === 'string' && username ? username : '未配置';
});

const passwordSummary = computed(() => {
  const password = config.value.password;
  return typeof password === 'string' && password.length > 0 ? '已配置（脱敏）' : '未配置';
});

const eurekaUrls = computed(() =>
  detail.value.eurekaConfig.service_urls.map((item) => item.url).filter(Boolean)
);

const ipVersionLabel = computed(() => {
  switch (detail.value.dnsConfig.ip_version) {
    case 'ipv6':
      return '仅 IPv6';
    case 'both':
      return 'IPv4 + IPv6';
    default:
      return '仅 IPv4';
  }
});

function instanceRowKey(_record: unknown, index?: number): string {
  return String(index ?? 0);
}
</script>

<style scoped>
.static-service-block + .static-service-block {
  margin-top: var(--space-3);
}

.empty-text {
  color: var(--color-text-tertiary);
}
</style>
