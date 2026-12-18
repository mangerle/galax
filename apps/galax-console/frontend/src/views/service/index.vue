<template>
  <div>
    <PageHeader title="服务列表" />

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchServices"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="服务名称">
          <a-input
            v-model:value="filterState.name"
            placeholder="请输入服务名称"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="服务发现类型">
          <a-select
            v-model:value="filterState.type"
            placeholder="请选择服务发现类型"
            allow-clear
            :options="typeOptions"
            @change="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchServices" />
    <NoOnlineNodeState
      v-else-if="noOnlineNode"
      description="启动数据面网关后即可查看网关聚合服务、实例与健康检查状态。"
      :loading="loading"
      @retry="fetchServices"
    />
    <TableSkeleton
      v-else-if="loading && rawDataSource.length === 0"
      :columns="columns.length"
      :rows="5"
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
        row-key="name"
        table-layout="fixed"
        size="middle"
        bordered
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无匹配的服务"
          description="调整筛选条件，或等待服务发现源同步实例后重试。"
          action-text="重置筛选"
          @action="handleReset"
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
            @click="openDetail(record as ServiceSummary)"
          >
            {{ record.name }}
          </button>
        </template>
        <template v-else-if="column.key === 'port'">
          <span class="numeric-text">{{ record.port ?? '-' }}</span>
        </template>
        <template v-else-if="column.key === 'serviceType'">
          <StatusTag :tone="serviceTypeTone(record.serviceType)">
            {{ record.serviceType || 'Static' }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'lb_policy'">
          <EllipsisText :text="record.lb_policy || 'round_robin'" mono />
        </template>
        <template v-else-if="column.key === 'protocol'">
          <StatusTag
            :tone="record.tls ? 'violet' : 'primary'"
            truncate
            :title="serviceProtocolLabel(record as ServiceSummary)"
          >
            {{ serviceProtocolLabel(record as ServiceSummary) }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'health'">
          <StatusTag
            :tone="instanceHealth(record).tone"
            :dot="instanceHealth(record).tone !== 'neutral'"
          >
            {{ instanceHealth(record).text }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button
              type="link"
              size="small"
              class="action-link"
              @click="showEditDrawer(record as ServiceSummary)"
            >
              编辑
            </a-button>
          </a-space>
        </template>
      </template>
      </a-table>
    </template>

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="xl"
      @close="closeDetail"
    >
      <ServiceDetailPanel v-if="detailRecord" :record="detailRecord" />
    </AppDrawer>

    <ServiceConfigDrawer
      :open="drawerVisible"
      :record="editingService"
      @close="closeDrawer"
      @saved="fetchServices"
    />
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, ref } from 'vue';
import { serviceApi } from '../../api/console';
import type { ServiceSummary } from '../../types/console';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { summarizeInstanceHealth, type InstanceHealthSummary } from '../../utils/serviceSummary';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useResourceList } from '../../composables/useResourceList';
import ServiceConfigDrawer from './components/ServiceConfigDrawer.vue';
import ServiceDetailPanel from './components/ServiceDetailPanel.vue';
import AppDrawer from '../../components/AppDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

interface ServiceListFilter {
  name: string;
  type: string | undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<ServiceListFilter>({
  initial: { name: '', type: undefined },
  codec: {
    decode: (query) => ({
      name: readQueryString(query, 'name'),
      type: readQueryOptionalString(query, 'type'),
    }),
    encode: (filter) => ({
      name: filter.name,
      type: filter.type,
    }),
    keys: ['name', 'type'],
  },
});

const {
  loading,
  loadError,
  noOnlineNode,
  items: rawDataSource,
  load: fetchServices,
} = useResourceList<ServiceSummary>({
  fetchList: () => serviceApi.list(),
  errorMessage: '加载服务列表失败',
  nodeAware: true,
});

const typeOptions = [
  { label: 'Static (静态配置)', value: 'Static' },
  { label: 'Nacos (Nacos 服务发现)', value: 'Nacos' },
  { label: 'Eureka (Eureka 服务发现)', value: 'Eureka' },
  { label: 'Dns (DNS 域名发现)', value: 'Dns' },
];

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '服务名称', dataIndex: 'name', key: 'name', width: '21%', ellipsis: true },
  { title: '服务类型', dataIndex: 'serviceType', key: 'serviceType', width: '11%' },
  { title: '服务端口', dataIndex: 'port', key: 'port', width: '10%', align: 'right' },
  { title: '负载均衡算法', dataIndex: 'lb_policy', key: 'lb_policy', width: '15%', ellipsis: true },
  { title: '兜底协议', key: 'protocol', width: '14%' },
  { title: '实例健康', key: 'health', width: '14%' },
  { title: '操作', key: 'action', width: '9%' },
];

function serviceProtocolLabel(record: ServiceSummary): string {
  return `${(record.protocol || 'http').toUpperCase()}${record.tls ? ' (TLS)' : ''}`;
}

const drawerVisible = ref(false);
const editingService = ref<ServiceSummary | null>(null);
const { detailOpen, detailRecord, openDetail, closeDetail } = useDetailDrawer<ServiceSummary>();
const detailTitle = computed(() =>
  detailRecord.value ? `服务详情：${detailRecord.value.name}` : '服务详情'
);

function instanceHealth(record: ServiceSummary): InstanceHealthSummary {
  return summarizeInstanceHealth(record.instances);
}

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const chips: Array<{ id: string; label: string; value: string }> = [];
  if (filter.name.trim()) {
    chips.push({ id: 'name', label: '服务名称', value: filter.name.trim() });
  }
  if (filter.type) {
    chips.push({ id: 'type', label: '服务发现类型', value: filter.type });
  }
  return chips;
});

function handleRemoveFilter(id: string): void {
  if (id === 'name') {
    patchApplied({ name: '' });
  } else if (id === 'type') {
    patchApplied({ type: undefined });
  }
}

const filteredDataSource = computed(() => {
  const keyword = appliedFilter.value.name.trim().toLowerCase();
  const type = appliedFilter.value.type;
  return rawDataSource.value.filter((svc) => {
    if (keyword && !svc.name.toLowerCase().includes(keyword)) {
      return false;
    }
    if (type && svc.serviceType !== type) {
      return false;
    }
    return true;
  });
});

function serviceTypeTone(type?: string): 'primary' | 'violet' | 'success' | 'warning' {
  if (type === 'Nacos') return 'primary';
  if (type === 'Dns') return 'violet';
  if (type === 'Eureka') return 'success';
  return 'warning';
}

const showEditDrawer = (record: ServiceSummary) => {
  editingService.value = record;
  drawerVisible.value = true;
};

const closeDrawer = () => {
  drawerVisible.value = false;
};

onMounted(() => {
  void fetchServices();
});
</script>

<style scoped>
.muted-text {
  color: var(--color-text-disabled);
}

.action-link {
  padding: 0;
}
</style>
