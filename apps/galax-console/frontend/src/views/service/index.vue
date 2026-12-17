<template>
  <div>
    <PageHeader title="服务列表" />

    <FilterBar
      :refresh-loading="loading"
      @search="handleSearch"
      @reset="handleReset"
      @refresh="fetchServices"
    >
      <a-form :model="filterState" layout="vertical">
        <a-row :gutter="[16, 12]">
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="服务名称">
              <a-input
                v-model:value="filterState.name"
                placeholder="请输入服务名称"
                allow-clear
                @pressEnter="handleSearch"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="服务发现类型">
              <a-select
                v-model:value="filterState.type"
                placeholder="请选择服务发现类型"
                allow-clear
                :options="typeOptions"
                @change="handleSearch"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchServices" />
    <!-- 服务数据表格 (参考路由列表的原生前置折叠展开列布局) -->
    <a-table
      v-else
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      :pagination="{ defaultPageSize: 20, showSizeChanger: true, pageSizeOptions: ['10', '20', '50', '100'], hideOnSinglePage: true }"
      rowKey="name"
      :scroll="{ x: 1000 }"
      size="middle"
      bordered
    >
      <!-- 展开子表格：服务实例详情 -->
      <template #expandedRowRender="{ record }">
        <div style="padding: 8px 16px; background: #fafafa">
          <h5 style="margin-bottom: 12px; font-weight: bold; color: rgba(0, 0, 0, 0.85)">
            服务实例列表
          </h5>
          <a-table
            :dataSource="record.instances || []"
            :columns="instanceColumns"
            :pagination="false"
            :scroll="{ x: 800 }"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record: instRecord }">
              <template v-if="column.key === 'healthy'">
                <a-tag v-if="instRecord.healthy" color="green">Healthy</a-tag>
                <a-tag v-else color="red">Unhealthy</a-tag>
              </template>
              <template v-else-if="column.key === 'metadata'">
                <a-space wrap v-if="instRecord.metadata && Object.keys(instRecord.metadata).length">
                  <a-tag v-for="(v, k) in instRecord.metadata" :key="k" color="cyan">
                    {{ k }}: {{ v }}
                  </a-tag>
                </a-space>
                <span v-else style="color: rgba(0, 0, 0, 0.25)">-</span>
              </template>
            </template>
          </a-table>
        </div>
      </template>

      <!-- 服务类型 Tag 渲染与操作列 (与路由配置列表保持一致) -->
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'serviceType'">
          <a-tag :color="record.serviceType === 'Nacos' ? 'blue' : record.serviceType === 'Dns' ? 'purple' : record.serviceType === 'Eureka' ? 'green' : 'orange'">
            {{ record.serviceType || 'Static' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'lb_policy'">
          <a-badge status="processing" :text="record.lb_policy || 'round_robin'" />
        </template>
        <template v-else-if="column.key === 'protocol'">
          <a-tag :color="record.tls ? 'purple' : 'blue'">
            {{ (record.protocol || 'http').toUpperCase() }}{{ record.tls ? ' (TLS)' : ' (明文)' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-button type="link" size="small" @click="showEditDrawer(record as ServiceSummary)">编辑</a-button>
        </template>
      </template>
    </a-table>

    <!-- 服务级配置编辑抽屉 -->
    <ServiceConfigDrawer
      :open="drawerVisible"
      :record="editingService"
      @close="closeDrawer"
      @saved="fetchServices"
    />
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { serviceApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { ServiceSummary } from '../../types/console';
import ServiceConfigDrawer from './components/ServiceConfigDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const loading = ref(false);
const loadError = ref('');
const rawDataSource = ref<ServiceSummary[]>([]);
const filteredDataSource = ref<ServiceSummary[]>([]);

const filterState = reactive({
  name: '',
  type: undefined as string | undefined,
});

const typeOptions = [
  { label: 'Static (静态配置)', value: 'Static' },
  { label: 'Nacos (Nacos服务发现)', value: 'Nacos' },
  { label: 'Eureka (Eureka服务发现)', value: 'Eureka' },
  { label: 'Dns (DNS域名发现)', value: 'Dns' },
];

const columns = [
  {
    title: '服务名称',
    dataIndex: 'name',
    key: 'name',
  },
  {
    title: '服务类型',
    dataIndex: 'serviceType',
    key: 'serviceType',
    width: 150,
  },
  {
    title: '服务端口',
    dataIndex: 'port',
    key: 'port',
    width: 100,
  },
  {
    title: '负载均衡算法',
    dataIndex: 'lb_policy',
    key: 'lb_policy',
    width: 200,
  },
  {
    title: '兜底路由协议',
    dataIndex: 'protocol',
    key: 'protocol',
    width: 180,
  },
  {
    title: '操作',
    key: 'action',
    width: 150,
    align: 'center',
    fixed: 'right',
  },
];

const instanceColumns = [
  {
    title: '实例 IP',
    dataIndex: 'ip',
    key: 'ip',
  },
  {
    title: '端口',
    dataIndex: 'port',
    key: 'port',
    width: 90,
  },
  {
    title: '权重',
    dataIndex: 'weight',
    key: 'weight',
    width: 90,
  },
  {
    title: '健康状态',
    dataIndex: 'healthy',
    key: 'healthy',
    width: 110,
  },
  {
    title: '协议',
    dataIndex: 'protocol',
    key: 'protocol',
    width: 100,
  },
  {
    title: '元数据',
    dataIndex: 'metadata',
    key: 'metadata',
  },
];

const drawerVisible = ref(false);
const editingService = ref<ServiceSummary | null>(null);

const fetchServices = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    rawDataSource.value = (await serviceApi.list()) || [];
    handleSearch();
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载服务列表失败');
  } finally {
    loading.value = false;
  }
};

const handleSearch = () => {
  let list = [...rawDataSource.value];
  if (filterState.name) {
    list = list.filter((svc) => svc.name.toLowerCase().includes(filterState.name.toLowerCase()));
  }
  if (filterState.type) {
    list = list.filter((svc) => svc.serviceType === filterState.type);
  }
  filteredDataSource.value = list;
};

const handleReset = () => {
  filterState.name = '';
  filterState.type = undefined;
  handleSearch();
};

const showEditDrawer = (record: ServiceSummary) => {
  editingService.value = record;
  drawerVisible.value = true;
};

const closeDrawer = () => {
  drawerVisible.value = false;
};

onMounted(() => {
  fetchServices();
});
</script>

