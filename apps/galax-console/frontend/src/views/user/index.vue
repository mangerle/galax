<template>
  <div>
    <PageHeader title="用户管理">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">
          <template #icon><PlusOutlined /></template>
          新增用户
        </a-button>
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchUsers" />
    <a-table
      v-else
      :columns="columns"
      :data-source="users"
      :loading="loading"
      row-key="username"
      size="middle"
      :scroll="{ x: 820 }"
      bordered
      :pagination="{
        defaultPageSize: 20,
        showSizeChanger: true,
        pageSizeOptions: ['10', '20', '50', '100'],
        hideOnSinglePage: true,
      }"
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'role'">
          <a-tag :color="record.role === 'admin' ? 'red' : 'blue'">
            {{ record.role === 'admin' ? '管理员' : '普通用户' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'createdAt'">
          {{ formatTime(record.createdAt) }}
        </template>
        <template v-else-if="column.key === 'updatedAt'">
          {{ formatTime(record.updatedAt) }}
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-tooltip v-if="record.username === currentUsername" title="不能删除当前登录用户">
              <span class="disabled-action">
                <a-button type="link" size="small" danger disabled>删除</a-button>
              </span>
            </a-tooltip>
            <a-popconfirm
              v-else
              title="确定删除该用户吗？"
              ok-text="删除"
              cancel-text="取消"
              @confirm="handleDelete(record)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <UserFormDrawer
      :open="drawerVisible"
      :mode="drawerMode"
      :record="editingUser"
      :submitting="submitting"
      @close="drawerVisible = false"
      @submit="handleSave"
    />
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, ref } from 'vue';
import { message } from 'ant-design-vue';
import { PlusOutlined } from '@ant-design/icons-vue';
import { userApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { UserView } from '../../types/console';
import { useUserStore } from '../../stores/user';
import PageHeader from '../../components/PageHeader.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import UserFormDrawer, {
  type UserFormSubmission,
} from './components/UserFormDrawer.vue';

const userStore = useUserStore();
const currentUsername = computed(() => userStore.currentUser.username);

const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const users = ref<UserView[]>([]);
const drawerVisible = ref(false);
const drawerMode = ref<'create' | 'edit'>('create');
const editingUser = ref<UserView | null>(null);

const columns = [
  { title: '用户名', dataIndex: 'username', key: 'username', width: 180 },
  { title: '角色', dataIndex: 'role', key: 'role', width: 120 },
  { title: '创建时间', dataIndex: 'createdAt', key: 'createdAt' },
  { title: '最后修改', dataIndex: 'updatedAt', key: 'updatedAt' },
  { title: '操作', key: 'action', width: 160, fixed: 'right' },
];

const formatTime = (ts: number) => {
  if (!ts) return '-';
  return new Date(ts * 1000).toLocaleString('zh-CN');
};

const fetchUsers = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    users.value = (await userApi.list()) || [];
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载用户列表失败');
  } finally {
    loading.value = false;
  }
};

const showCreateDrawer = () => {
  drawerMode.value = 'create';
  editingUser.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: UserView) => {
  drawerMode.value = 'edit';
  editingUser.value = record;
  drawerVisible.value = true;
};

const handleSave = async (payload: UserFormSubmission) => {
  submitting.value = true;
  try {
    if (payload.mode === 'create') {
      await userApi.create({
        username: payload.username,
        password: payload.password,
        role: payload.role,
      });
      message.success('用户创建成功');
    } else {
      // 仅发送变更字段，避免未改 role 时误刷 updated_at
      const update: { password?: string; role?: 'admin' | 'user' } = {};
      if (payload.password) update.password = payload.password;
      if (editingUser.value && payload.role !== editingUser.value.role) {
        update.role = payload.role;
      }
      if (!update.password && !update.role) {
        message.info('未做任何修改');
        return;
      }
      await userApi.update(payload.username, update);
      message.success('用户更新成功');
    }
    drawerVisible.value = false;
    await fetchUsers();
  } catch (error) {
    message.error(
      getErrorMessage(error, payload.mode === 'create' ? '创建用户失败' : '更新用户失败')
    );
  } finally {
    submitting.value = false;
  }
};

const handleDelete = async (record: UserView) => {
  if (record.username === currentUsername.value) {
    message.warning('不能删除当前登录用户');
    return;
  }
  try {
    await userApi.remove(record.username);
    message.success('用户已删除');
    await fetchUsers();
  } catch (error) {
    message.error(getErrorMessage(error, '删除用户失败'));
  }
};

onMounted(() => {
  fetchUsers();
});
</script>

<style scoped>
.disabled-action {
  display: inline-block;
  cursor: not-allowed;
}
</style>
