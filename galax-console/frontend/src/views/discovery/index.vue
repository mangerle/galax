<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">服务来源</h3>
    <div style="margin-bottom: 16px">
      <a-space>
        <a-button type="primary" @click="showAddDrawer">新增服务来源</a-button>
        <a-button @click="fetchSources">
          <template #icon><RedoOutlined /></template>
        </a-button>
      </a-space>
    </div>

    <a-table
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="id"
      bordered
      :pagination="false"
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'type'">
          <a-tag :color="typeColor(record.type)">{{ record.type }}</a-tag>
        </template>
        <template v-else-if="column.key === 'detail'">
          <span v-if="record.type === 'Nacos'">{{ record.config.server_addr }}</span>
          <span v-else-if="record.type === 'Dns'">
            {{ record.config.domain }}:{{ record.config.port ?? '80/443' }}
          </span>
          <span v-else-if="record.type === 'Eureka'">
            {{ ((record.config.service_urls as string[]) || []).join(', ') }}
          </span>
          <span v-else>
            服务数: {{ Object.keys((record.config.services as Record<string, unknown>) || {}).length }}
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
import { RedoOutlined } from '@ant-design/icons-vue';
import { discoveryApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { DiscoverySourceSummary } from '../../types/console';
import DiscoveryFormDrawer from './components/DiscoveryFormDrawer.vue';

const loading = ref(false);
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
  { title: '操作', key: 'action', width: 140 },
];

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
  try {
    dataSource.value = (await discoveryApi.list()) || [];
  } catch (error) {
    message.error(getErrorMessage(error, '加载服务来源失败'));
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
