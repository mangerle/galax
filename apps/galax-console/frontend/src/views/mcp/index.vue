<template>
  <div>
    <PageHeader title="MCP 管理">
      <template #extra>
        <a-button type="primary" @click="showAddDrawer">添加 MCP 服务</a-button>
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchMcpServices"
    >
      <a-form :model="filterState" layout="vertical">
        <a-row :gutter="[16, 12]">
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="服务 ID">
              <a-input
                v-model:value="filterState.name"
                placeholder="服务 ID（例：petstore）"
                allow-clear
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="上游服务">
              <a-input
                v-model:value="filterState.upstream"
                placeholder="上游服务"
                allow-clear
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12" :lg="8">
            <a-form-item label="是否启用">
              <a-select
                v-model:value="filterState.enabled"
                placeholder="全部状态"
                allow-clear
              >
                <a-select-option :value="true">启用</a-select-option>
                <a-select-option :value="false">禁用</a-select-option>
              </a-select>
            </a-form-item>
          </a-col>
        </a-row>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchMcpServices" />
    <!-- 列表数据表格 -->
    <a-table
      v-else
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      rowKey="id"
      size="middle"
      :scroll="{ x: 960 }"
      bordered
      :pagination="{ defaultPageSize: 20, showSizeChanger: true, pageSizeOptions: ['10', '20', '50', '100'], hideOnSinglePage: true }"
    >
      <template #bodyCell="{ column, record }">
        <!-- 服务 ID 超链接跳转详情 -->
        <template v-if="column.key === 'id'">
          <a-button type="link" size="small" class="service-link" @click="goDetail(record.id)">
            {{ record.id }}
          </a-button>
        </template>

        <!-- 启用状态开关（可直接切换） -->
        <template v-else-if="column.key === 'enabled'">
          <a-switch
            :checked="record.enabled"
            :loading="togglingIds.has(record.id)"
            :disabled="togglingIds.has(record.id)"
            size="small"
            @change="(checked: boolean | string | number) => handleToggleEnabled(record, Boolean(checked))"
          />
        </template>

        <!-- 上游服务 -->
        <template v-else-if="column.key === 'upstream'">
          <span v-if="record.upstream">{{ record.upstream }}</span>
          <span v-else style="color: #bfbfbf;">未关联</span>
        </template>

        <!-- 规范来源 -->
        <template v-else-if="column.key === 'source'">
          <span class="cell-ellipsis" :title="formatSource(record.openapi?.source)">
            {{ formatSource(record.openapi?.source) }}
          </span>
        </template>

        <!-- 操作 -->
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="goDetail(record.id)">详情</a-button>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定要删除这个 MCP 服务吗？"
              ok-text="确定"
              cancel-text="取消"
              @confirm="handleDelete(record.id)"
            >
              <a-button type="link" danger size="small">删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 新建/编辑侧边栏抽屉组件 -->
    <McpFormDrawer
      :visible="drawerState.visible"
      :mode="drawerState.mode"
      :record="drawerState.record"
      :submitting="submitting"
      @close="closeDrawer"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { ref, onMounted, computed } from 'vue';
import { useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { McpServiceSummary } from '../../types/console';
import McpFormDrawer from './components/McpFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const router = useRouter();
const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const togglingIds = ref<Set<string>>(new Set());
const dataSource = ref<McpServiceSummary[]>([]);

// 搜索过滤状态
const filterState = ref({
  name: '',
  enabled: undefined as boolean | undefined,
  upstream: ''
});

// 列表列定义
const columns = [
  { title: '服务 ID', dataIndex: 'id', key: 'id', width: '220px' },
  { title: '上游服务', dataIndex: 'upstream', key: 'upstream', width: '220px' },
  { title: '规范来源', key: 'source', ellipsis: true },
  { title: '启用', dataIndex: 'enabled', key: 'enabled', width: '100px', align: 'center' },
  { title: '操作', key: 'action', width: '220px', align: 'center', fixed: 'right' }
];

// 抽屉侧边栏状态
const drawerState = ref({
  visible: false,
  mode: 'create' as 'create' | 'edit',
  record: null as any
});

// 计算根据搜索条件过滤后的数据源
const filteredDataSource = computed(() => {
  return dataSource.value.filter(item => {
    const matchesName = !filterState.value.name || item.id.toLowerCase().includes(filterState.value.name.toLowerCase());
    const matchesEnabled = filterState.value.enabled === undefined || item.enabled === filterState.value.enabled;
    const matchesUpstream = !filterState.value.upstream || (item.upstream && item.upstream.toLowerCase().includes(filterState.value.upstream.toLowerCase()));
    return matchesName && matchesEnabled && matchesUpstream;
  });
});

// 规范来源格式化展示
const formatSource = (source: any) => {
  if (!source) return '-';
  if (source.type === 'local') return `本地: ${source.path}`;
  if (source.type === 'remote') return `远程: ${source.url}`;
  if (source.type === 'inline') return `内联文本 (${source.content?.length ?? 0} 字符)`;
  return '-';
};

// 获取 MCP 服务列表
const fetchMcpServices = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    dataSource.value = (await mcpApi.list()) || [];
  } catch (e) {
    loadError.value = getErrorMessage(e, '加载 MCP 服务列表失败');
  } finally {
    loading.value = false;
  }
};

const handleReset = () => {
  filterState.value = {
    name: '',
    enabled: undefined,
    upstream: ''
  };
};

// 切换启用状态（直接调 update 接口，复用列表 record 中的完整配置）
const handleToggleEnabled = async (record: any, checked: boolean) => {
  if (togglingIds.value.has(record.id)) return;
  const nextSet = new Set(togglingIds.value);
  nextSet.add(record.id);
  togglingIds.value = nextSet;

  const prevEnabled = record.enabled;
  record.enabled = checked;
  const payload = {
    id: record.id,
    enabled: checked,
    description: record.description ?? null,
    base_path: record.base_path ?? null,
    openapi: record.openapi,
    upstream: record.upstream ?? null
  };
  try {
    await mcpApi.update(record.id, payload);
    message.success(`已${checked ? '启用' : '禁用'} MCP 服务 [${record.id}]`);
  } catch (e) {
    record.enabled = prevEnabled;
    message.error(getErrorMessage(e, '切换失败'));
  } finally {
    const cleaned = new Set(togglingIds.value);
    cleaned.delete(record.id);
    togglingIds.value = cleaned;
  }
};

// 显示添加侧滑抽屉
const showAddDrawer = () => {
  drawerState.value = {
    visible: true,
    mode: 'create',
    record: null
  };
};

// 显示编辑侧滑抽屉
const showEditDrawer = (record: any) => {
  drawerState.value = {
    visible: true,
    mode: 'edit',
    record
  };
};

const closeDrawer = () => {
  drawerState.value.visible = false;
};

// 抽屉提交处理
const handleDrawerSubmit = async (submitData: Record<string, unknown>) => {
  submitting.value = true;
  try {
    if (drawerState.value.mode === 'edit') {
      await mcpApi.update(String(submitData.id), submitData);
      message.success('更新 MCP 服务成功');
    } else {
      await mcpApi.create(submitData);
      message.success('添加 MCP 服务成功');
    }
    closeDrawer();
    fetchMcpServices();
  } catch (e) {
    message.error(getErrorMessage(e, '保存失败'));
  } finally {
    submitting.value = false;
  }
};

// 删除服务
const handleDelete = async (id: string) => {
  try {
    await mcpApi.remove(id);
    message.success(`已成功删除 MCP 服务 [${id}]`);
    fetchMcpServices();
  } catch (e) {
    message.error(getErrorMessage(e, '删除失败'));
  }
};

// 跳转到集成详情页
const goDetail = (id: string) => {
  router.push({ path: '/mcp/detail', query: { id } });
};

onMounted(() => {
  fetchMcpServices();
});
</script>

<style scoped>
.service-link {
  padding: 0;
  font-weight: 600;
}

.cell-ellipsis {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
