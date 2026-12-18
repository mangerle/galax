<template>
  <div>
    <PageHeader title="路由配置">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">创建路由</a-button>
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
        :scroll="{ x: 1320 }"
        size="middle"
        row-key="name"
        v-model:expandedRowKeys="expandedRowKeys"
        bordered
        @expand="handleExpand"
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无路由配置"
          description="创建路由或将筛选条件调整后重试。"
          action-text="创建路由"
          @action="showCreateDrawer"
        />
      </template>

      <template #expandedRowRender="{ record }">
        <RouteExpandedPlugins
          :plugins="routePluginsMap[record.name] || []"
          :loading="Boolean(routePluginsLoading[record.name])"
          @configure="(plugin) => handleEditPlugin(record, plugin)"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'name'">
          <EllipsisText :text="record.name" mono />
        </template>
        <template v-else-if="column.key === 'order'">
          <StatusTag tone="neutral">{{ record.order ?? 0 }}</StatusTag>
        </template>
        <template v-else-if="column.key === 'domains'">
          <EllipsisText
            :text="record.domains?.length ? record.domains.join(', ') : ''"
            mono
          />
        </template>
        <template v-else-if="column.key === 'paths'">
          <a-space v-if="record.paths?.length" size="small" wrap>
            <StatusTag
              v-for="path in record.paths"
              :key="path"
              tone="primary"
              class="mono-text"
            >{{ path }}</StatusTag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'methods'">
          <a-space v-if="record.methods?.length" size="small" wrap>
            <StatusTag v-for="method in record.methods" :key="method" tone="violet">{{ method }}</StatusTag>
          </a-space>
          <StatusTag v-else tone="neutral">ALL</StatusTag>
        </template>
        <template v-else-if="column.key === 'queries'">
          <a-space v-if="record.queries?.length" size="small" wrap>
            <StatusTag
              v-for="(q, idx) in record.queries"
              :key="idx"
              tone="info"
              class="mono-text"
            >
              {{ q.key }} ({{ q.matchType }}): {{ q.matchValue }}
            </StatusTag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'services'">
          <span v-if="record.upstreamType === 'static'">
            <StatusTag tone="success">静态站点</StatusTag>
            <StatusTag :tone="record.staticMount === 'alias' ? 'info' : 'neutral'" class="tag-spacing">
              {{ record.staticMount === 'alias' ? 'Alias' : 'Root' }}
            </StatusTag>
            <span class="mono-text">{{ record.staticSiteName }}</span>
          </span>
          <template v-else>
            <StatusTag :tone="record.tls ? 'violet' : 'primary'" class="tag-spacing">
              {{ (record.scheme || 'http').toUpperCase() }}{{ record.tls ? ' (TLS)' : ' (明文)' }}
            </StatusTag>
            <span v-if="record.upstreamType === 'lb'">
              <StatusTag tone="info">负载均衡</StatusTag>
              <span class="mono-text">{{ record.serviceName }}</span>
            </span>
            <span v-else-if="record.upstreamType === 'direct'">
              <StatusTag tone="warning">静态直连</StatusTag>
              <span class="mono-text">{{ record.directHost }}</span>
            </span>
          </template>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
              编辑
            </a-button>
            <a-button
              type="link"
              size="small"
              class="action-link"
              @click="showRoutePluginDrawer(record)"
            >
              插件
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

    <RoutePluginDrawer
      :open="pluginListDrawer.visible"
      :route-name="pluginListDrawer.routeName"
      :loading="pluginListDrawer.loading"
      :plugins="pluginListDrawer.plugins"
      @close="pluginListDrawer.visible = false"
      @configure="openPluginConfigDrawer"
    />

    <PluginConfigDrawer
      :open="pluginConfigDrawer.visible"
      :plugin="pluginConfigDrawer.plugin"
      :route-name="pluginListDrawer.routeName"
      :submitting="pluginSaving"
      scope="route"
      @close="pluginConfigDrawer.visible = false"
      @submit="handleRoutePluginConfigSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { domainApi, routeApi, serviceApi, staticSiteApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { routeDefToView, type RouteDefinitionDto, type RouteView } from '../../utils/routeCodec';
import { readQueryStringList } from '../../utils/queryParams';
import type {
  PluginConfigPayload,
  PluginViewItem,
  ServiceNameItem,
} from '../../types/console';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';
import RouteFormDrawer from './components/RouteFormDrawer.vue';
import RoutePluginDrawer from './components/RoutePluginDrawer.vue';
import RouteExpandedPlugins from './components/RouteExpandedPlugins.vue';

interface RouteListFilter {
  names: string[];
  domains: string[];
  services: string[];
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<RouteListFilter>({
  initial: { names: [], domains: [], services: [] },
  codec: {
    decode: (query) => ({
      names: readQueryStringList(query, 'names'),
      domains: readQueryStringList(query, 'domains'),
      services: readQueryStringList(query, 'services'),
    }),
    encode: (filter) => ({
      names: filter.names,
      domains: filter.domains,
      services: filter.services,
    }),
    keys: ['names', 'domains', 'services'],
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

const expandedRowKeys = ref<string[]>([]);
const routePluginsMap = ref<Record<string, PluginViewItem[]>>({});
const routePluginsLoading = reactive<Record<string, boolean>>({});

const columns = [
  { title: '路由名称', dataIndex: 'name', key: 'name', width: 160 },
  { title: 'Order', dataIndex: 'order', key: 'order', width: 80, align: 'right' },
  { title: '关联域名', dataIndex: 'domains', key: 'domains', width: 180 },
  { title: '匹配路径', dataIndex: 'paths', key: 'paths', width: 180 },
  { title: '方法', dataIndex: 'methods', key: 'methods', width: 120 },
  { title: 'Query 参数', dataIndex: 'queries', key: 'queries', width: 180 },
  { title: '目标服务', dataIndex: 'services', key: 'services', width: 180 },
  { title: '操作', key: 'action', width: 180, fixed: 'right' },
];

function routeTargetName(route: RouteView): string {
  if (route.upstreamType === 'lb') return route.serviceName;
  if (route.upstreamType === 'direct') return route.directHost;
  if (route.upstreamType === 'static') return route.staticSiteName;
  return '';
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

const pluginListDrawer = reactive<{
  visible: boolean;
  routeName: string;
  loading: boolean;
  plugins: PluginViewItem[];
}>({
  visible: false,
  routeName: '',
  loading: false,
  plugins: [],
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
  routePluginsLoading[routeName] = true;
  try {
    const plugins = (await routeApi.listPlugins(routeName, true)) || [];
    routePluginsMap.value = {
      ...routePluginsMap.value,
      [routeName]: plugins
        .filter((plugin) => plugin.enabled)
        .sort((a, b) => (a.priority || 0) - (b.priority || 0)),
    };
  } catch (error) {
    message.error(getErrorMessage(error, `加载路由 ${routeName} 的插件列表失败`));
  } finally {
    routePluginsLoading[routeName] = false;
  }
}

async function reloadExpandedPlugins(): Promise<void> {
  await Promise.all(expandedRowKeys.value.map((name) => fetchRoutePlugins(name)));
}

async function reloadRoutes(): Promise<void> {
  routePluginsMap.value = {};
  await loadRouteList();
  if (!loadError.value) {
    // 已删除路由的展开 key 需要清理，避免刷新后继续请求不存在的插件列表
    const existingNames = new Set(rawDataSource.value.map((route) => route.name));
    expandedRowKeys.value = expandedRowKeys.value.filter((name) => existingNames.has(name));
    await reloadExpandedPlugins();
  }
}

async function refreshAll(): Promise<void> {
  await Promise.all([reloadRoutes(), loadOptions()]);
}

const handleExpand = (expanded: boolean, record: RouteView) => {
  if (expanded) {
    void fetchRoutePlugins(record.name);
  }
};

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

async function showRoutePluginDrawer(record: RouteView): Promise<void> {
  pluginListDrawer.routeName = record.name;
  pluginListDrawer.visible = true;
  pluginListDrawer.loading = true;
  pluginListDrawer.plugins = [];
  try {
    pluginListDrawer.plugins = (await routeApi.listPlugins(record.name)) || [];
  } catch (error) {
    message.error(getErrorMessage(error, '获取路由插件配置失败'));
  } finally {
    pluginListDrawer.loading = false;
  }
}

const openPluginConfigDrawer = (plugin: PluginViewItem) => {
  pluginConfigDrawer.plugin = plugin;
  pluginConfigDrawer.visible = true;
};

const handleEditPlugin = (routeRecord: RouteView, pluginRecord: PluginViewItem) => {
  pluginListDrawer.routeName = routeRecord.name;
  openPluginConfigDrawer(pluginRecord);
};

async function refreshPluginListDrawer(routeName: string): Promise<void> {
  if (!pluginListDrawer.visible) return;
  try {
    pluginListDrawer.plugins = (await routeApi.listPlugins(routeName)) || [];
  } catch {
    // 插件清单刷新失败不覆盖已保存结果提示
  }
}

async function handleRoutePluginConfigSubmit(payload: PluginConfigPayload): Promise<void> {
  if (!pluginConfigDrawer.plugin) return;
  const routeName = pluginListDrawer.routeName;
  await runPluginMutation({
    action: () => routeApi.updatePlugin(routeName, pluginConfigDrawer.plugin!.name, payload),
    successMessage: payload.enabled ? '插件配置已保存' : '插件已禁用',
    errorMessage: '保存插件配置失败',
    onSuccess: async () => {
      pluginConfigDrawer.visible = false;
      await Promise.allSettled([
        fetchRoutePlugins(routeName),
        refreshPluginListDrawer(routeName),
      ]);
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void loadOptions();
  void reloadRoutes();
});
</script>

<style scoped>

.tag-spacing {
  margin-right: var(--space-1);
}

.action-link {
  padding: 0;
}
</style>
