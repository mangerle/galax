<template>
  <div>
    <PageHeader title="静态站点">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">新增静态站点</a-button>
        <RefreshButton :loading="loading" @click="fetchSites" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchSites" />
    <a-table
      v-else
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="id"
      size="middle"
      :scroll="{ x: 960 }"
      bordered
      :pagination="false"
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'root'">
          <a-tooltip :title="record.root">
            <span class="cell-ellipsis">{{ record.root }}</span>
          </a-tooltip>
        </template>
        <template v-else-if="column.key === 'spa'">
          <a-tag :color="record.spa_fallback ? 'green' : 'default'">
            {{ record.spa_fallback ? '开启' : '关闭' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'precompressed'">
          <a-space v-if="record.precompressed?.length" size="small" wrap>
            <a-tag v-for="encoding in record.precompressed" :key="encoding" color="blue">
              {{ encoding }}
            </a-tag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'cacheRules'">
          <span>{{ (record.cache_control ?? []).length }} 条</span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定要删除这个静态站点吗？仍被路由引用时将无法删除"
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

    <StaticSiteFormDrawer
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
import { onMounted, ref } from 'vue';
import { message } from 'ant-design-vue';
import { staticSiteApi } from '../../api/console';
import { useConfigStatusStore } from '../../stores/configStatus';
import { getErrorMessage } from '../../utils/request';
import type { StaticSiteConfig } from '../../types/console';
import StaticSiteFormDrawer from './components/StaticSiteFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const configStatusStore = useConfigStatusStore();
const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const dataSource = ref<StaticSiteConfig[]>([]);
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');
const editingRecord = ref<StaticSiteConfig | null>(null);

const columns = [
  { title: '站点 ID', dataIndex: 'id', key: 'id', width: 160 },
  { title: '根目录 (root)', dataIndex: 'root', key: 'root' },
  { title: '首页文件', dataIndex: 'index', key: 'index', width: 130 },
  { title: 'SPA 回退', key: 'spa', width: 100 },
  { title: '预压缩', key: 'precompressed', width: 130 },
  { title: '缓存规则', key: 'cacheRules', width: 100 },
  { title: '操作', key: 'action', width: 140, fixed: 'right' },
];

const fetchSites = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    dataSource.value = (await staticSiteApi.list()) || [];
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载静态站点失败');
  } finally {
    loading.value = false;
  }
};

const showCreateDrawer = () => {
  drawerMode.value = 'add';
  editingId.value = '';
  editingRecord.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: StaticSiteConfig) => {
  drawerMode.value = 'edit';
  editingId.value = record.id;
  editingRecord.value = record;
  drawerVisible.value = true;
};

const handleSubmit = async (payload: StaticSiteConfig) => {
  submitting.value = true;
  try {
    if (drawerMode.value === 'add') {
      await staticSiteApi.create(payload);
      message.success('创建静态站点成功');
    } else {
      await staticSiteApi.update(editingId.value, payload);
      message.success('更新静态站点成功');
    }
    drawerVisible.value = false;
    await fetchSites();
    void configStatusStore.refresh();
  } catch (error) {
    message.error(getErrorMessage(error, '保存静态站点失败'));
  } finally {
    submitting.value = false;
  }
};

const handleDelete = async (id: string) => {
  try {
    await staticSiteApi.remove(id);
    message.success('删除静态站点成功');
    await fetchSites();
    void configStatusStore.refresh();
  } catch (error) {
    message.error(getErrorMessage(error, '删除静态站点失败'));
  }
};

onMounted(() => {
  fetchSites();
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
