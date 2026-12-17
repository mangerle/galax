<template>
  <div>
    <PageHeader title="服务来源">
      <template #extra>
        <a-button type="primary" @click="showAddDrawer">新增服务来源</a-button>
        <RefreshButton :loading="loading" @click="fetchSources" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchSources" />
    <a-table
      v-else
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="id"
      size="middle"
      :scroll="{ x: 840 }"
      bordered
      :pagination="false"
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'type'">
          <a-tag :color="typeColor(record.type)">{{ record.type }}</a-tag>
        </template>
        <template v-else-if="column.key === 'detail'">
          <span class="cell-ellipsis" :title="sourceDetail(record)">
            {{ sourceDetail(record) }}
          </span>
        </template>
        <template v-else-if="column.key === 'enabled'">
          <a-switch
            :checked="record.enabled !== false"
            :loading="Boolean(togglingMap[record.id])"
            @change="(checked: boolean) => handleToggle(record, checked)"
          />
        </template>
        <template v-else-if="column.key === 'active'">
          <a-tag v-if="record.enabled === false" color="default">已停用</a-tag>
          <a-tag v-else-if="record.active" color="green">已生效</a-tag>
          <a-tag v-else color="warning">未生效</a-tag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定要删除这个服务来源吗？"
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

    <DiscoveryFormDrawer
      :open="drawerVisible"
      :mode="drawerMode"
      :record="editingRecord"
      :submitting="submitting"
      @close="drawerVisible = false"
      @submit="handleSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { discoveryApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { DiscoverySourceSummary } from '../../types/console';
import DiscoveryFormDrawer from './components/DiscoveryFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const dataSource = ref<DiscoverySourceSummary[]>([]);
const togglingMap = reactive<Record<string, boolean>>({});
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');
const editingRecord = ref<DiscoverySourceSummary | null>(null);

const columns = [
  { title: 'ID', dataIndex: 'id', key: 'id' },
  { title: '类型', dataIndex: 'type', key: 'type', width: 100 },
  { title: '详情', key: 'detail' },
  { title: '启用', key: 'enabled', width: 90 },
  { title: '运行状态', key: 'active', width: 100 },
  { title: '操作', key: 'action', width: 140, fixed: 'right' },
];

const sourceDetail = (record: DiscoverySourceSummary): string => {
  const config = (record.config ?? {}) as Record<string, unknown>;
  if (record.type === 'Nacos') {
    return String(config.server_addr ?? '');
  }
  if (record.type === 'Dns') {
    return `${String(config.domain ?? '')}:${String(config.port ?? '80/443')}`;
  }
  if (record.type === 'Eureka') {
    const urls = (config.service_urls as string[]) || [];
    return urls.join(', ');
  }
  const services = (config.services as Record<string, unknown>) || {};
  return `服务数: ${Object.keys(services).length}`;
};

const typeColor = (type: string): string => {
  switch (type) {
    case 'Nacos':
      return 'blue';
    case 'Dns':
      return 'purple';
    case 'Eureka':
      return 'green';
    default:
      return 'orange';
  }
};

const fetchSources = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    dataSource.value = (await discoveryApi.list()) || [];
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载服务来源失败');
  } finally {
    loading.value = false;
  }
};

const handleToggle = async (record: DiscoverySourceSummary, checked: boolean) => {
  togglingMap[record.id] = true;
  try {
    await discoveryApi.toggle(record.id, checked);
    record.enabled = checked;
    message.success(`已${checked ? '启用' : '停用'}服务来源 [${record.id}]`);
    await fetchSources();
  } catch (error) {
    message.error(getErrorMessage(error, '切换状态失败'));
  } finally {
    togglingMap[record.id] = false;
  }
};

const showAddDrawer = () => {
  drawerMode.value = 'add';
  editingId.value = '';
  editingRecord.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: DiscoverySourceSummary) => {
  drawerMode.value = 'edit';
  editingId.value = record.id;
  editingRecord.value = record;
  drawerVisible.value = true;
};

const handleSubmit = async (payload: Record<string, unknown>) => {
  submitting.value = true;
  try {
    if (drawerMode.value === 'add') {
      await discoveryApi.create(payload);
      message.success('添加成功');
    } else {
      await discoveryApi.update(editingId.value, payload);
      message.success('更新成功');
    }
    drawerVisible.value = false;
    await fetchSources();
  } catch (error) {
    message.error(getErrorMessage(error, '保存失败'));
  } finally {
    submitting.value = false;
  }
};

const handleDelete = async (id: string) => {
  try {
    await discoveryApi.remove(id);
    message.success('删除成功');
    await fetchSources();
  } catch (error) {
    message.error(getErrorMessage(error, '删除失败'));
  }
};

onMounted(() => {
  fetchSources();
});
</script>

<style scoped>
.cell-ellipsis {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 420px;
}
</style>
