<template>
  <div>
    <PageHeader title="路由配置">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">创建路由</a-button>
      </template>
    </PageHeader>

    <FilterBar
      :refresh-loading="loading"
      @search="handleSearch"
      @reset="handleReset"
      @refresh="fetchRoutes"
    >
      <a-form :model="filterState" layout="vertical">
        <a-row :gutter="[16, 12]">
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="路由名称">
              <a-select
                v-model:value="filterState.names"
                mode="multiple"
                placeholder="请选择路由"
                allow-clear
                :options="nameOptions"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="关联域名">
              <a-select
                v-model:value="filterState.domains"
                mode="multiple"
                placeholder="请选择域名"
                allow-clear
                :options="domainOptions"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="目标服务">
              <a-select
                v-model:value="filterState.services"
                mode="multiple"
                placeholder="请选择服务"
                allow-clear
                :options="serviceOptions"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchRoutes" />
    <!-- 路由展示表格 -->
    <a-table
      v-else
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      :pagination="tablePagination"
      :scroll="{ x: 1320 }"
      size="middle"
      row-key="name"
      v-model:expandedRowKeys="expandedRowKeys"
      bordered
      @expand="handleExpand"
    >
      <template #expandedRowRender="{ record }">
        <div style="padding: 8px 16px; background: #fafafa">
          <h5 style="margin-bottom: 12px; font-weight: bold">已启用插件：</h5>
          <a-table
            :dataSource="routePluginsMap[record.name] || []"
            :columns="pluginColumns"
            :pagination="false"
            :scroll="{ x: 640 }"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record: pluginRecord }">
              <template v-if="column.key === 'action'">
                <a-button
                  type="link"
                  size="small"
                  @click="handleEditPlugin(record, pluginRecord)"
                >配置</a-button>
              </template>
            </template>
            <template #emptyText>
              <span style="color: rgba(0, 0, 0, 0.45)">该路由暂未开启任何插件</span>
            </template>
          </a-table>
        </div>
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'order'">
          <a-tag color="orange">{{ record.order ?? 0 }}</a-tag>
        </template>
        <template v-else-if="column.key === 'domains'">
          <a-tooltip v-if="record.domains?.length" :title="record.domains.join(', ')">
            <span class="cell-ellipsis">{{ record.domains.join(', ') }}</span>
          </a-tooltip>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'paths'">
          <a-space v-if="record.paths?.length" size="small" wrap>
            <a-tag v-for="path in record.paths" :key="path" color="blue">{{ path }}</a-tag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'methods'">
          <a-space v-if="record.methods?.length" size="small" wrap>
            <a-tag v-for="method in record.methods" :key="method" color="purple">{{ method }}</a-tag>
          </a-space>
          <a-tag v-else color="default">ALL</a-tag>
        </template>
        <template v-else-if="column.key === 'queries'">
          <a-space v-if="record.queries?.length" size="small" wrap>
            <a-tag v-for="(q, idx) in record.queries" :key="idx" color="cyan">
              {{ q.key }} ({{ q.matchType }}): {{ q.matchValue }}
            </a-tag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'services'">
          <span v-if="record.upstreamType === 'static'">
            <a-tag color="green">静态站点</a-tag>
            <a-tag v-if="record.staticMount === 'alias'" color="blue" style="margin-left: 4px">Alias</a-tag>
            <a-tag v-else color="default" style="margin-left: 4px">Root</a-tag>
            {{ record.staticSiteName }}
          </span>
          <template v-else>
            <a-tag :color="record.tls ? 'purple' : 'blue'" style="margin-right: 4px">
              {{ (record.scheme || 'http').toUpperCase() }}{{ record.tls ? ' (TLS)' : ' (明文)' }}
            </a-tag>
            <span v-if="record.upstreamType === 'lb'">
              <a-tag color="cyan">负载均衡</a-tag> {{ record.serviceName }}
            </span>
            <span v-else-if="record.upstreamType === 'direct'">
              <a-tag color="orange">静态直连</a-tag> {{ record.directHost }}
            </span>
          </template>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-button type="link" size="small" @click="showRoutePluginDrawer(record)">插件</a-button>
            <a-popconfirm
              title="确定删除此路由吗？"
              ok-text="确认"
              cancel-text="取消"
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 路由创建/编辑抽屉 -->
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

    <!-- 路由级插件清单抽屉 -->
    <RoutePluginDrawer
      :open="pluginListDrawer.visible"
      :route-name="pluginListDrawer.routeName"
      :loading="pluginListDrawer.loading"
      :plugins="pluginListDrawer.plugins"
      @close="pluginListDrawer.visible = false"
      @configure="openPluginConfigDrawer"
    />

    <!-- 公共插件配置抽屉（复用统一注册表） -->
    <PluginConfigDrawer
      :open="pluginConfigDrawer.visible"
      :plugin="pluginConfigDrawer.plugin"
      :route-name="pluginListDrawer.routeName"
      :submitting="pluginConfigDrawer.saving"
      scope="route"
      @close="pluginConfigDrawer.visible = false"
      @submit="handleRoutePluginConfigSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { domainApi, routeApi, serviceApi, staticSiteApi } from '../../api/console';
import { useConfigStatusStore } from '../../stores/configStatus';
import { getErrorMessage } from '../../utils/request';
import { routeDefToView, type RouteDefinitionDto, type RouteView } from '../../utils/routeCodec';
import type {
  PluginConfigPayload,
  PluginViewItem,
  ServiceNameItem,
} from '../../types/console';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import RouteFormDrawer from './components/RouteFormDrawer.vue';
import RoutePluginDrawer from './components/RoutePluginDrawer.vue';

const configStatusStore = useConfigStatusStore();
const loading = ref(false);
const loadError = ref('');
const routeSubmitting = ref(false);
const rawDataSource = ref<RouteView[]>([]);
const filteredDataSource = ref<RouteView[]>([]);
const allServices = ref<ServiceNameItem[]>([]);
const staticSiteNames = ref<string[]>([]);
const domainListOptions = ref<Array<{ label: string; value: string }>>([]);

const filterState = reactive({
  names: [] as string[],
  domains: [] as string[],
  services: [] as string[],
});

const nameOptions = ref<Array<{ label: string; value: string }>>([]);
const domainOptions = ref<Array<{ label: string; value: string }>>([]);
const serviceOptions = ref<Array<{ label: string; value: string }>>([]);
const expandedRowKeys = ref<string[]>([]);
const routePluginsMap = ref<Record<string, PluginViewItem[]>>({});
const tablePagination = {
  defaultPageSize: 20,
  showSizeChanger: true,
  pageSizeOptions: ['10', '20', '50', '100'],
  hideOnSinglePage: true,
};

const columns = [
  { title: '路由名称', dataIndex: 'name', key: 'name', width: 140 },
  { title: 'Order', dataIndex: 'order', key: 'order', width: 80, align: 'center' },
  { title: '关联域名', dataIndex: 'domains', key: 'domains', width: 180 },
  { title: '匹配路径', dataIndex: 'paths', key: 'paths', width: 180 },
  { title: '方法', dataIndex: 'methods', key: 'methods', width: 120 },
  { title: 'Query参数', dataIndex: 'queries', key: 'queries', width: 180 },
  { title: '目标服务', dataIndex: 'services', key: 'services', width: 180 },
  { title: '操作', key: 'action', width: 180, fixed: 'right' },
];

const pluginColumns = [
  { title: '插件名称', dataIndex: 'title', key: 'title', width: 180 },
  { title: '分类', dataIndex: 'category', key: 'category', width: 120 },
  { title: '优先级', dataIndex: 'priority', key: 'priority', width: 100 },
  { title: '操作', key: 'action', width: 100 },
];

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
  saving: boolean;
}>({
  visible: false,
  plugin: null,
  saving: false,
});

const fetchServices = async () => {
  try {
    allServices.value = (await serviceApi.listNames()) || [];
  } catch {
    // 非阻断式加载
  }
};

const fetchStaticSiteNames = async () => {
  try {
    staticSiteNames.value = (await staticSiteApi.listNames()) || [];
  } catch {
    // 非阻断式加载
  }
};

const fetchDomainList = async () => {
  try {
    const res = (await domainApi.list()) || [];
    domainListOptions.value = res.map((d) => ({ label: d.host, value: d.host }));
  } catch {
    // 非阻断式加载
  }
};

const fetchRoutePlugins = async (routeName: string) => {
  try {
    const plugins = (await routeApi.listPlugins(routeName, true)) || [];
    routePluginsMap.value[routeName] = plugins
      .filter((p) => p.enabled)
      .sort((a, b) => (a.priority || 0) - (b.priority || 0));
  } catch (error) {
    message.error(getErrorMessage(error, `加载路由 ${routeName} 的插件列表失败`));
  }
};

const fetchRoutes = async () => {
  loading.value = true;
  loadError.value = '';
  routePluginsMap.value = {};
  try {
    const [routesRes] = await Promise.all([routeApi.list(), fetchServices(), fetchStaticSiteNames()]);
    rawDataSource.value = (routesRes || []).map(routeDefToView);

    nameOptions.value = rawDataSource.value.map((item) => ({ label: item.name, value: item.name }));

    const domains = new Set<string>();
    const services = new Set<string>();
    rawDataSource.value.forEach((item) => {
      item.domains?.forEach((d) => domains.add(d));
      if (item.upstreamType === 'lb' && item.serviceName) {
        services.add(item.serviceName);
      } else if (item.upstreamType === 'direct' && item.directHost) {
        services.add(item.directHost);
      } else if (item.upstreamType === 'static' && item.staticSiteName) {
        services.add(item.staticSiteName);
      }
    });
    allServices.value.forEach((s) => {
      if (s.name) services.add(s.name);
    });

    domainOptions.value = Array.from(domains).map((d) => ({ label: d, value: d }));
    serviceOptions.value = Array.from(services).map((s) => ({ label: s, value: s }));

    handleSearch();
    expandedRowKeys.value.forEach((name) => {
      fetchRoutePlugins(name);
    });
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载路由列表失败');
  } finally {
    loading.value = false;
  }
};

const handleSearch = () => {
  let list = [...rawDataSource.value];
  if (filterState.names.length > 0) {
    list = list.filter((r) => filterState.names.includes(r.name));
  }
  if (filterState.domains.length > 0) {
    list = list.filter((r) => r.domains?.some((d) => filterState.domains.includes(d)));
  }
  if (filterState.services.length > 0) {
    list = list.filter((r) => {
      if (r.upstreamType === 'lb' && r.serviceName) {
        return filterState.services.includes(r.serviceName);
      }
      if (r.upstreamType === 'direct' && r.directHost) {
        return filterState.services.includes(r.directHost);
      }
      if (r.upstreamType === 'static' && r.staticSiteName) {
        return filterState.services.includes(r.staticSiteName);
      }
      return false;
    });
  }
  filteredDataSource.value = list;
};

const handleReset = () => {
  filterState.names = [];
  filterState.domains = [];
  filterState.services = [];
  handleSearch();
};

const handleExpand = (expanded: boolean, record: RouteView) => {
  if (expanded) {
    fetchRoutePlugins(record.name);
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

const handleRouteSubmit = async (payload: RouteDefinitionDto) => {
  routeSubmitting.value = true;
  try {
    if (routeDrawer.isEdit) {
      await routeApi.update(routeDrawer.editName, payload);
      message.success('修改路由成功');
    } else {
      await routeApi.create(payload);
      message.success('创建路由成功');
    }
    routeDrawer.visible = false;
    await fetchRoutes();
    void configStatusStore.refresh();
  } catch (error) {
    message.error(getErrorMessage(error, routeDrawer.isEdit ? '修改路由失败' : '创建路由失败'));
  } finally {
    routeSubmitting.value = false;
  }
};

const handleDelete = async (name: string) => {
  try {
    await routeApi.remove(name);
    message.success('删除路由成功');
    await fetchRoutes();
    void configStatusStore.refresh();
  } catch (error) {
    message.error(getErrorMessage(error, '删除路由失败'));
  }
};

const showRoutePluginDrawer = async (record: RouteView) => {
  pluginListDrawer.routeName = record.name;
  pluginListDrawer.visible = true;
  pluginListDrawer.loading = true;
  try {
    pluginListDrawer.plugins = (await routeApi.listPlugins(record.name)) || [];
  } catch (error) {
    message.error(getErrorMessage(error, '获取路由插件配置失败'));
  } finally {
    pluginListDrawer.loading = false;
  }
};

const openPluginConfigDrawer = (plugin: PluginViewItem) => {
  pluginConfigDrawer.plugin = plugin;
  pluginConfigDrawer.visible = true;
};

const handleEditPlugin = (routeRecord: RouteView, pluginRecord: PluginViewItem) => {
  pluginListDrawer.routeName = routeRecord.name;
  openPluginConfigDrawer(pluginRecord);
};

const handleRoutePluginConfigSubmit = async (payload: PluginConfigPayload) => {
  if (!pluginConfigDrawer.plugin) return;
  const routeName = pluginListDrawer.routeName;
  pluginConfigDrawer.saving = true;
  try {
    await routeApi.updatePlugin(routeName, pluginConfigDrawer.plugin.name, payload);
    message.success(payload.enabled ? '插件配置已保存' : '插件已禁用');
    pluginConfigDrawer.visible = false;
    await fetchRoutePlugins(routeName);
    void configStatusStore.refresh();
    if (pluginListDrawer.visible) {
      pluginListDrawer.plugins = (await routeApi.listPlugins(routeName)) || [];
    }
  } catch (error) {
    message.error(getErrorMessage(error, '保存插件配置失败'));
  } finally {
    pluginConfigDrawer.saving = false;
  }
};

onMounted(() => {
  fetchRoutes();
  fetchDomainList();
});
</script>

<style scoped>
.cell-ellipsis {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 180px;
}
</style>
