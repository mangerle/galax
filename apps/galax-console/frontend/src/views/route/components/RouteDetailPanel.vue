<template>
  <div>
    <a-form layout="vertical" class="readonly-form">
      <FormSection title="基础信息" description="路由名称、优先级与关联域名">
        <a-form-item label="路由名称">
          <span class="readonly-value mono-text">{{ route.name }}</span>
        </a-form-item>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="匹配优先级 (Order)">
              <span class="readonly-value numeric-text">{{ route.order ?? 0 }}</span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="Host 匹配器">
              <span class="readonly-value mono-text">{{ hostMatcherText }}</span>
            </a-form-item>
          </a-col>
        </a-row>
        <a-form-item label="关联域名">
          <a-space v-if="route.domains?.length" size="small" wrap>
            <StatusTag v-for="domain in route.domains" :key="domain" tone="primary" class="mono-text">
              {{ domain }}
            </StatusTag>
          </a-space>
          <span v-else class="readonly-value muted-text">未限制域名（关联所有域名）</span>
        </a-form-item>
      </FormSection>

      <FormSection title="匹配规则" description="路径、方法、请求头、查询参数与前缀裁剪">
        <a-form-item label="匹配路径 (支持多路径 OR 匹配)">
          <a-space v-if="route.paths?.length" size="small" wrap>
            <StatusTag v-for="path in route.paths" :key="path" tone="primary" class="mono-text">
              {{ path }}
            </StatusTag>
          </a-space>
          <span v-else class="readonly-value muted-text">未配置路径</span>
        </a-form-item>

        <a-form-item label="方法（Method）">
          <a-space v-if="route.methods?.length" size="small" wrap>
            <StatusTag v-for="method in route.methods" :key="method" tone="violet">
              {{ method }}
            </StatusTag>
          </a-space>
          <StatusTag v-else tone="neutral">ALL</StatusTag>
        </a-form-item>

        <a-form-item label="请求头（Header）">
          <a-table
            v-if="route.headers?.length"
            :dataSource="route.headers"
            :columns="matchColumns"
            :pagination="false"
            :row-key="matchRowKey"
            :scroll="{ x: 520 }"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record }">
              <template v-if="column.key === 'key'">
                <span class="mono-text">{{ record.key }}</span>
              </template>
              <template v-else-if="column.key === 'matchType'">
                <span>{{ matchTypeLabel(record.matchType) }}</span>
              </template>
              <template v-else-if="column.key === 'matchValue'">
                <span class="mono-text">{{ record.matchValue }}</span>
              </template>
            </template>
          </a-table>
          <span v-else class="readonly-value muted-text">未配置请求头匹配</span>
        </a-form-item>

        <a-form-item label="URL 参数（Query）">
          <a-table
            v-if="route.queries?.length"
            :dataSource="route.queries"
            :columns="matchColumns"
            :pagination="false"
            :row-key="matchRowKey"
            :scroll="{ x: 520 }"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record }">
              <template v-if="column.key === 'key'">
                <span class="mono-text">{{ record.key }}</span>
              </template>
              <template v-else-if="column.key === 'matchType'">
                <span>{{ matchTypeLabel(record.matchType) }}</span>
              </template>
              <template v-else-if="column.key === 'matchValue'">
                <span class="mono-text">{{ record.matchValue }}</span>
              </template>
            </template>
          </a-table>
          <span v-else class="readonly-value muted-text">未配置 Query 匹配</span>
        </a-form-item>

        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="裁剪前缀级数 (Strip Prefix)">
              <span class="readonly-value numeric-text">{{ route.stripPrefix ?? '未设置' }}</span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="裁剪指定级数 (Strip Index)">
              <span class="readonly-value numeric-text">{{ route.stripIndex ?? '未设置' }}</span>
            </a-form-item>
          </a-col>
        </a-row>
      </FormSection>

      <FormSection title="超时与连接策略" description="覆写上游建连、读写、空闲超时与 TCP Keepalive">
        <TimeoutDetailFields
          :timeout="route.timeout"
          enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用服务级或全局默认配置"
        />
      </FormSection>

      <FormSection title="目标服务" description="选择服务发现、静态直连或静态站点上游">
        <a-form-item label="目标服务类型">
          <span class="readonly-value">{{ UPSTREAM_TYPE_DETAIL_LABELS[route.upstreamType] }}</span>
        </a-form-item>

        <template v-if="route.upstreamType === 'static'">
          <a-form-item label="静态站点">
            <span class="readonly-value mono-text">{{ route.staticSiteName || '-' }}</span>
          </a-form-item>
          <a-form-item label="静态站点挂载语义 (static_mount)">
            <span class="readonly-value">{{ staticMountSummary }}</span>
          </a-form-item>
        </template>
        <a-form-item v-else-if="route.upstreamType === 'lb'" label="目标微服务">
          <span class="readonly-value mono-text">{{ route.serviceName || '-' }}</span>
        </a-form-item>
        <a-form-item v-else label="目标直连地址">
          <span class="readonly-value mono-text">{{ route.directHost || '-' }}</span>
        </a-form-item>

        <a-row v-if="route.upstreamType !== 'static'" :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="协议类型">
              <span class="readonly-value">{{ routeProtocolLabel(route) }}</span>
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="启用 TLS 加密">
              <span class="readonly-value">{{ route.tls ? '已开启' : '未开启' }}</span>
            </a-form-item>
          </a-col>
        </a-row>
      </FormSection>
    </a-form>

    <div class="nested-table-panel">
      <h5 class="nested-table-title">路由插件</h5>
      <a-table
        :loading="loading"
        :dataSource="plugins"
        :columns="pluginColumns"
        :pagination="false"
        :scroll="{ x: 600 }"
        rowKey="name"
        size="small"
        bordered
      >
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'title'">
            <EllipsisText :text="formatPluginTitle(record.title, record.name)" />
          </template>
          <template v-else-if="column.key === 'category'">
            <span>{{ pluginCategoryLabel(record.category) }}</span>
          </template>
          <template v-else-if="column.key === 'priority'">
            <span class="numeric-text">{{ record.priority ?? -100 }}</span>
          </template>
          <template v-else-if="column.key === 'enabled'">
            <StatusTag :tone="record.enabled ? 'success' : 'neutral'" :dot="record.enabled">
              {{ record.enabled ? '已启用' : '未启用' }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'action'">
            <a-button
              type="link"
              size="small"
              class="action-link"
              @click="emit('configure', record as PluginViewItem)"
            >
              配置
            </a-button>
          </template>
        </template>
        <template #emptyText>
          <span class="empty-text">暂无可用插件</span>
        </template>
      </a-table>
    </div>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import type { PluginViewItem } from '../../../types/console';
import type { RouteView } from '../../../utils/routeCodec';
import { routeProtocolLabel } from '../../../utils/routeSummary';
import { formatPluginTitle } from '../../../utils/pluginTitle';
import EllipsisText from '../../../components/EllipsisText.vue';
import FormSection from '../../../components/FormSection.vue';
import StatusTag from '../../../components/StatusTag.vue';
import TimeoutDetailFields from '../../../components/TimeoutDetailFields.vue';

const props = withDefaults(
  defineProps<{
    route: RouteView;
    plugins: PluginViewItem[];
    loading?: boolean;
  }>(),
  { loading: false }
);

const emit = defineEmits<{
  (e: 'configure', plugin: PluginViewItem): void;
}>();

const UPSTREAM_TYPE_DETAIL_LABELS: Record<RouteView['upstreamType'], string> = {
  lb: '服务发现 (负载均衡)',
  direct: '静态直连 (物理地址/外部域名)',
  static: '静态站点 (本地静态资源)',
};

const MATCH_TYPE_LABELS: Record<string, string> = {
  PRE: '前缀匹配',
  EQUAL: '精确匹配',
  REGULAR: '正则匹配',
};

const PLUGIN_CATEGORY_LABELS: Record<string, string> = {
  auth: '认证授权',
  security: '安全防护',
  traffic: '流量控制',
};

const matchColumns = [
  { title: 'Key', dataIndex: 'key', key: 'key', width: 150 },
  { title: '条件', dataIndex: 'matchType', key: 'matchType', width: 110 },
  { title: '值', dataIndex: 'matchValue', key: 'matchValue' },
];

const pluginColumns = [
  { title: '插件名称', dataIndex: 'title', key: 'title', ellipsis: true },
  { title: '分类', dataIndex: 'category', key: 'category', width: 112 },
  { title: '优先级', dataIndex: 'priority', key: 'priority', width: 88, align: 'right' },
  { title: '状态', key: 'enabled', width: 96 },
  { title: '操作', key: 'action', width: 80 },
];

function matchTypeLabel(type: string): string {
  return MATCH_TYPE_LABELS[type] ?? type;
}

function matchRowKey(_record: unknown, index?: number): string {
  return String(index ?? 0);
}

function pluginCategoryLabel(category?: string): string {
  if (!category) {
    return '-';
  }
  return PLUGIN_CATEGORY_LABELS[category] ?? category;
}

const hostMatcherText = computed(() => {
  const matcher = props.route.hostMatcher;
  if (!matcher) {
    return '未配置';
  }
  return matcher.type === 'Regex' ? `正则：${matcher.pattern}` : `前缀：${matcher.value}`;
});

const staticMountSummary = computed(() => {
  if (props.route.upstreamType !== 'static') {
    return '不适用（非静态站点路由）';
  }
  return props.route.staticMount === 'alias'
    ? 'Alias 语义（自动裁剪挂载前缀）'
    : 'Root 语义（完整请求路径映射）';
});
</script>

<style scoped>
.empty-text {
  color: var(--color-text-tertiary);
}
</style>
