<template>
  <div>
    <PageHeader title="路由配置">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="创建路由"
          @click="showCreateDrawer"
        />
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="refreshAll"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="路由名称">
          <a-select
            v-model:value="filterState.names"
            mode="multiple"
            placeholder="请选择路由"
            allow-clear
            :options="nameOptions"
            @change="applyFilter"
          />
        </a-form-item>
        <a-form-item label="关联域名">
          <a-select
            v-model:value="filterState.domains"
            mode="multiple"
            placeholder="请选择域名"
            allow-clear
            :options="domainOptions"
            @change="applyFilter"
          />
        </a-form-item>
        <a-form-item label="目标服务">
          <a-select
            v-model:value="filterState.services"
            mode="multiple"
            placeholder="请选择服务"
            allow-clear
            :options="serviceOptions"
            @change="applyFilter"
          />
        </a-form-item>
        <a-form-item label="协议类型">
          <a-select
            v-model:value="filterState.protocol"
            placeholder="全部协议"
            allow-clear
            :options="protocolOptions"
            @change="applyFilter"
          />
        </a-form-item>
        <a-form-item label="服务类型">
          <a-select
            v-model:value="filterState.upstreamType"
            placeholder="全部类型"
            allow-clear
            :options="upstreamTypeOptions"
            @change="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="reloadRoutes" />
    <TableSkeleton
      v-else-if="loading && rawDataSource.length === 0"
      :columns="columns.length"
      :rows="6"
    />
    <template v-else>
      <ListSummaryBar
        :count="filteredDataSource.length"
        :filters="activeFilters"
        @remove="handleRemoveFilter"
        @clear="handleReset"
      />
      <a-table
        :loading="loading"
        :dataSource="filteredDataSource"
        :columns="columns"
        :pagination="pagination"
        table-layout="fixed"
        size="middle"
        row-key="name"
        bordered
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无路由配置"
          description="创建路由或将筛选条件调整后重试。"
          action-text="创建路由"
          @action="showCreateDrawer"
        />
      </template>

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'name'">
          <button
            type="button"
            class="cell-link mono-text"
            :title="record.name"
            @click="openDetail(record)"
          >
            {{ record.name }}
          </button>
        </template>
        <template v-else-if="column.key === 'domains'">
          <EllipsisText :text="routeDomains(record)" mono fallback="-" />
        </template>
        <template v-else-if="column.key === 'paths'">
          <EllipsisText :text="routePaths(record)" mono fallback="-" />
        </template>
        <template v-else-if="column.key === 'methods'">
          <StatusTag tone="violet" truncate :title="routeMethods(record)">
            {{ routeMethods(record) }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'protocol'">
          <StatusTag
            :tone="record.tls ? 'violet' : 'primary'"
            truncate
            :title="routeProtocolLabel(record)"
          >
            {{ routeProtocolLabel(record) }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'upstreamType'">
          <StatusTag
            :tone="routeUpstreamTone(record.upstreamType)"
            truncate
            :title="routeUpstreamLabel(record.upstreamType)"
          >
            {{ routeUpstreamLabel(record.upstreamType) }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'services'">
          <div v-if="record.upstreamType === 'static'" class="cell-inline">
            <EllipsisText :text="record.staticSiteName" mono />
            <StatusTag :tone="record.staticMount === 'alias' ? 'info' : 'neutral'">
              {{ record.staticMount === 'alias' ? 'Alias' : 'Root' }}
            </StatusTag>
          </div>
          <EllipsisText v-else :text="routeTargetName(record)" mono />
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
              编辑
            </a-button>
            <a-popconfirm
              title="确定删除该路由吗？"
              ok-text="删除"
              cancel-text="取消"
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" class="action-link" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
      </a-table>
    </template>

    <RouteFormDrawer
      :open="routeDrawer.visible"
      :is-edit="routeDrawer.isEdit"
      :record="routeDrawer.record"
      :services="allServices"
      :static-sites="staticSiteNames"
      :domain-options="domainListOptions"
      :submitting="routeSubmitting"
      @close="routeDrawer.visible = false"
      @submit="handleRouteSubmit"
    />

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="xl"
      @close="closeDetail"
    >
      <RouteDetailPanel
        v-if="detailRecord"
        :route="detailRecord"
        :plugins="detailPlugins"
        :loading="detailPluginsLoading"
        @configure="handleDetailConfigure"
      />
    </AppDrawer>

    <PluginConfigDrawer
      :open="pluginConfigDrawer.visible"
      :plugin="pluginConfigDrawer.plugin"
      :route-name="detailRecord?.name ?? ''"
      :submitting="pluginSaving"
      scope="route"
      @close="pluginConfigDrawer.visible = false"
      @submit="handleRoutePluginConfigSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { domainApi, routeApi, serviceApi, staticSiteApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { routeDefToView, type RouteDefinitionDto, type RouteView } from '../../utils/routeCodec';
import { readQueryOptionalString, readQueryStringList } from '../../utils/queryParams';
import {
  ROUTE_UPSTREAM_TYPE_LABELS as UPSTREAM_TYPE_LABELS,
  joinRouteValues,
  routeProtocolLabel,
  routeTargetName,
} from '../../utils/routeSummary';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import type {
  PluginConfigPayload,
  PluginViewItem,
  ServiceNameItem,
} from '../../types/console';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import AppDrawer from '../../components/AppDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';
import RouteDetailPanel from './components/RouteDetailPanel.vue';
import RouteFormDrawer from './components/RouteFormDrawer.vue';

type RouteUpstreamTypeFilter = RouteView['upstreamType'];

interface RouteListFilter {
  names: string[];
  domains: string[];
  services: string[];
  protocol: string | undefined;
  upstreamType: RouteUpstreamTypeFilter | undefined;
}

const upstreamTypeOptions: Array<{ label: string; value: RouteUpstreamTypeFilter }> = [
  { label: UPSTREAM_TYPE_LABELS.lb, value: 'lb' },
  { label: UPSTREAM_TYPE_LABELS.direct, value: 'direct' },
  { label: UPSTREAM_TYPE_LABELS.static, value: 'static' },
];

function normalizeUpstreamType(raw: string | undefined): RouteUpstreamTypeFilter | undefined {
  if (raw === 'lb' || raw === 'direct' || raw === 'static') {
    return raw;
  }
  return undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<RouteListFilter>({
  initial: {
    names: [],
    domains: [],
    services: [],
    protocol: undefined,
    upstreamType: undefined,
  },
  codec: {
    decode: (query) => ({
      names: readQueryStringList(query, 'names'),
      domains: readQueryStringList(query, 'domains'),
      services: readQueryStringList(query, 'services'),
      protocol: readQueryOptionalString(query, 'protocol'),
      upstreamType: normalizeUpstreamType(readQueryOptionalString(query, 'upstreamType')),
    }),
    encode: (filter) => ({
      names: filter.names,
      domains: filter.domains,
      services: filter.services,
      protocol: filter.protocol,
      upstreamType: filter.upstreamType,
    }),
    keys: ['names', 'domains', 'services', 'protocol', 'upstreamType'],
  },
});

const {
  loading,
  loadError,
  items: rawDataSource,
  load: loadRouteList,
} = useResourceList<RouteView>({
  fetchList: async () => ((await routeApi.list()) || []).map(routeDefToView),
  errorMessage: '加载路由列表失败',
});

const { submitting: routeSubmitting, runAction: runRouteMutation } = useMutationFeedback();
const { submitting: pluginSaving, runAction: runPluginMutation } = useMutationFeedback();

const allServices = ref<ServiceNameItem[]>([]);
const staticSiteNames = ref<string[]>([]);
const domainListOptions = ref<Array<{ label: string; value: string }>>([]);

const detailPlugins = ref<PluginViewItem[]>([]);
const detailPluginsLoading = ref(false);
const {
  detailOpen,
  detailRecord,
  openDetail: openDetailDrawer,
  closeDetail,
} = useDetailDrawer<RouteView>();
const detailTitle = computed(() =>
  detailRecord.value ? `路由详情：${detailRecord.value.name}` : '路由详情'
);

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '路由名称', dataIndex: 'name', key: 'name', width: '12%', ellipsis: true },
  { title: '关联域名', key: 'domains', width: '12%', ellipsis: true },
  { title: '匹配路径', key: 'paths', width: '14%', ellipsis: true },
  { title: '方法', key: 'methods', width: '8%', ellipsis: true },
  { title: '协议', key: 'protocol', width: '10%' },
  { title: '服务类型', key: 'upstreamType', width: '11%' },
  { title: '目标服务', key: 'services', width: '14%', ellipsis: true },
  { title: '操作', key: 'action', width: '13%' },
];

function routeDomains(route: RouteView): string {
  return joinRouteValues(route.domains);
}

function routePaths(route: RouteView): string {
  return joinRouteValues(route.paths);
}

function routeMethods(route: RouteView): string {
  const text = joinRouteValues(route.methods, '/');
  return text || 'ALL';
}

function routeUpstreamTone(type: RouteView['upstreamType']): 'info' | 'warning' | 'success' {
  if (type === 'direct') return 'warning';
  if (type === 'static') return 'success';
  return 'info';
}

function routeUpstreamLabel(type: RouteView['upstreamType']): string {
  return UPSTREAM_TYPE_LABELS[type] || '-';
}

const nameOptions = computed(() =>
  rawDataSource.value.map((item) => ({ label: item.name, value: item.name }))
);

const domainOptions = computed(() => {
  const domains = new Set<string>();
  for (const item of rawDataSource.value) {
    item.domains?.forEach((domain) => domains.add(domain));
  }
  return Array.from(domains).map((domain) => ({ label: domain, value: domain }));
});

const serviceOptions = computed(() => {
  const services = new Set<string>();
  for (const item of rawDataSource.value) {
    const target = routeTargetName(item);
    if (target) services.add(target);
  }
  for (const service of allServices.value) {
    if (service.name) services.add(service.name);
  }
  return Array.from(services).map((service) => ({ label: service, value: service }));
});

const protocolOptions = computed(() => {
  const protocols = new Set<string>();
  for (const item of rawDataSource.value) {
    protocols.add(routeProtocolLabel(item));
  }
  return Array.from(protocols)
    .sort()
    .map((protocol) => ({ label: protocol, value: protocol }));
});

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const chips: Array<{ id: string; label: string; value: string }> = [];
  for (const name of filter.names) {
    chips.push({ id: `names:${name}`, label: '路由名称', value: name });
  }
  for (const domain of filter.domains) {
    chips.push({ id: `domains:${domain}`, label: '关联域名', value: domain });
  }
  for (const service of filter.services) {
    chips.push({ id: `services:${service}`, label: '目标服务', value: service });
  }
  if (filter.protocol) {
    chips.push({ id: 'protocol', label: '协议类型', value: filter.protocol });
  }
  if (filter.upstreamType) {
    chips.push({
      id: 'upstreamType',
      label: '服务类型',
      value: UPSTREAM_TYPE_LABELS[filter.upstreamType],
    });
  }
  return chips;
});

function handleRemoveFilter(id: string): void {
  const separator = id.indexOf(':');
  const field = separator === -1 ? id : id.slice(0, separator);
  const value = separator === -1 ? '' : id.slice(separator + 1);
  const filter = appliedFilter.value;
  if (field === 'names') {
    patchApplied({ names: filter.names.filter((item) => item !== value) });
  } else if (field === 'domains') {
    patchApplied({ domains: filter.domains.filter((item) => item !== value) });
  } else if (field === 'services') {
    patchApplied({ services: filter.services.filter((item) => item !== value) });
  } else if (field === 'protocol') {
    patchApplied({ protocol: undefined });
  } else if (field === 'upstreamType') {
    patchApplied({ upstreamType: undefined });
  }
}

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  return rawDataSource.value.filter((route) => {
    if (filter.names.length > 0 && !filter.names.includes(route.name)) {
      return false;
    }
    if (filter.domains.length > 0 && !route.domains?.some((d) => filter.domains.includes(d))) {
      return false;
    }
    if (filter.services.length > 0) {
      const target = routeTargetName(route);
      if (!target || !filter.services.includes(target)) {
        return false;
      }
    }
    if (filter.protocol && routeProtocolLabel(route) !== filter.protocol) {
      return false;
    }
    if (filter.upstreamType && route.upstreamType !== filter.upstreamType) {
      return false;
    }
    return true;
  });
});

const routeDrawer = reactive<{
  visible: boolean;
  isEdit: boolean;
  editName: string;
  record: RouteView | null;
}>({
  visible: false,
  isEdit: false,
  editName: '',
  record: null,
});

const pluginConfigDrawer = reactive<{
  visible: boolean;
  plugin: PluginViewItem | null;
}>({
  visible: false,
  plugin: null,
});

async function loadOptions(): Promise<void> {
  const [servicesResult, sitesResult, domainsResult] = await Promise.allSettled([
    serviceApi.listNames(),
    staticSiteApi.listNames(),
    domainApi.list(),
  ]);
  if (servicesResult.status === 'fulfilled') {
    allServices.value = servicesResult.value || [];
  }
  if (sitesResult.status === 'fulfilled') {
    staticSiteNames.value = sitesResult.value || [];
  }
  if (domainsResult.status === 'fulfilled') {
    domainListOptions.value = (domainsResult.value || []).map((domain) => ({
      label: domain.host,
      value: domain.host,
    }));
  }
}

async function fetchRoutePlugins(routeName: string): Promise<void> {
  detailPluginsLoading.value = true;
  try {
    const plugins = (await routeApi.listPlugins(routeName)) || [];
    // 仅当抽屉仍停留在该路由时回填，避免快速切换条目时旧响应覆盖新内容
    if (detailRecord.value?.name !== routeName) return;
    detailPlugins.value = [...plugins].sort(
      (a, b) => Number(b.enabled) - Number(a.enabled) || (a.priority || 0) - (b.priority || 0)
    );
  } catch (error) {
    if (detailRecord.value?.name === routeName) {
      message.error(getErrorMessage(error, `加载路由 ${routeName} 的插件列表失败`));
    }
  } finally {
    if (detailRecord.value?.name === routeName) {
      detailPluginsLoading.value = false;
    }
  }
}

async function reloadRoutes(): Promise<void> {
  await loadRouteList();
  if (loadError.value || !detailOpen.value || !detailRecord.value) return;
  // 列表刷新后同步详情抽屉中的当前记录；记录已被删除时关闭抽屉避免展示陈旧数据
  const latest = rawDataSource.value.find((route) => route.name === detailRecord.value?.name);
  if (!latest) {
    closeDetail();
    return;
  }
  detailRecord.value = latest;
  await fetchRoutePlugins(latest.name);
}

async function refreshAll(): Promise<void> {
  await Promise.all([reloadRoutes(), loadOptions()]);
}

function openDetail(record: RouteView): void {
  openDetailDrawer(record);
  detailPlugins.value = [];
  void fetchRoutePlugins(record.name);
}

const showCreateDrawer = () => {
  routeDrawer.isEdit = false;
  routeDrawer.editName = '';
  routeDrawer.record = null;
  routeDrawer.visible = true;
};

const showEditDrawer = (record: RouteView) => {
  routeDrawer.isEdit = true;
  routeDrawer.editName = record.name;
  routeDrawer.record = record;
  routeDrawer.visible = true;
};

async function handleRouteSubmit(payload: RouteDefinitionDto): Promise<void> {
  const editing = routeDrawer.isEdit;
  await runRouteMutation({
    action: () =>
      editing ? routeApi.update(routeDrawer.editName, payload) : routeApi.create(payload),
    successMessage: editing ? '修改路由成功' : '创建路由成功',
    errorMessage: editing ? '修改路由失败' : '创建路由失败',
    onSuccess: async () => {
      routeDrawer.visible = false;
      await reloadRoutes();
    },
    refreshConfigStatus: true,
  });
}

async function handleDelete(name: string): Promise<void> {
  await runRouteMutation({
    action: () => routeApi.remove(name),
    successMessage: '删除路由成功',
    errorMessage: '删除路由失败',
    onSuccess: reloadRoutes,
    refreshConfigStatus: true,
  });
}

const openPluginConfigDrawer = (plugin: PluginViewItem) => {
  pluginConfigDrawer.plugin = plugin;
  pluginConfigDrawer.visible = true;
};

function handleDetailConfigure(plugin: PluginViewItem): void {
  openPluginConfigDrawer(plugin);
}

async function handleRoutePluginConfigSubmit(payload: PluginConfigPayload): Promise<void> {
  const plugin = pluginConfigDrawer.plugin;
  const routeName = detailRecord.value?.name;
  if (!plugin || !routeName) return;
  await runPluginMutation({
    action: () => routeApi.updatePlugin(routeName, plugin.name, payload),
    successMessage: payload.enabled ? '插件配置已保存' : '插件已禁用',
    errorMessage: '保存插件配置失败',
    onSuccess: async () => {
      pluginConfigDrawer.visible = false;
      await fetchRoutePlugins(routeName);
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void loadOptions();
  void reloadRoutes();
});
</script>
