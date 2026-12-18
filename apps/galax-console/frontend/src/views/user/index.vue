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
    <TableSkeleton
      v-else-if="loading && users.length === 0"
      :columns="columns.length"
      :rows="5"
    />
    <template v-else>
      <ListSummaryBar :count="users.length" />
      <a-table
        :columns="columns"
        :data-source="users"
        :loading="loading"
        row-key="username"
        size="middle"
        :scroll="{ x: 880 }"
        bordered
        :pagination="pagination"
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无用户"
          description="新增用户后，可分配管理员或普通用户角色。"
          action-text="新增用户"
          @action="showCreateDrawer"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'username'">
          <EllipsisText :text="record.username" mono />
        </template>
        <template v-else-if="column.key === 'role'">
          <StatusTag :tone="record.role === 'admin' ? 'warning' : 'primary'">
            {{ record.role === 'admin' ? '管理员' : '普通用户' }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'createdAt'">
          <span class="numeric-text">{{ formatDateTimeSeconds(record.createdAt) }}</span>
        </template>
        <template v-else-if="column.key === 'updatedAt'">
          <span class="numeric-text">{{ formatDateTimeSeconds(record.updatedAt) }}</span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
              编辑
            </a-button>
            <a-tooltip v-if="record.username === currentUsername" title="不能删除当前登录用户">
              <span class="disabled-action">
                <a-button type="link" size="small" class="action-link" danger disabled>
                  删除
                </a-button>
              </span>
            </a-tooltip>
            <a-popconfirm
              v-else
              title="确定删除该用户吗？"
              ok-text="删除"
              cancel-text="取消"
              @confirm="handleDelete(record)"
            >
              <a-button type="link" size="small" class="action-link" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
      </a-table>
    </template>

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
import type { UserView } from '../../types/console';
import { formatDateTimeSeconds } from '../../utils/dateFormat';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useTablePaginationQuery } from '../../composables/useTablePaginationQuery';
import { useUserStore } from '../../stores/user';
import PageHeader from '../../components/PageHeader.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';
import UserFormDrawer, {
  type UserFormSubmission,
} from './components/UserFormDrawer.vue';

const userStore = useUserStore();
const currentUsername = computed(() => userStore.currentUser.username);
const { pagination } = useTablePaginationQuery();

const {
  loading,
  loadError,
  items: users,
  load: fetchUsers,
} = useResourceList<UserView>({
  fetchList: () => userApi.list(),
  errorMessage: '加载用户列表失败',
});

const { submitting, runAction } = useMutationFeedback();
const drawerVisible = ref(false);
const drawerMode = ref<'create' | 'edit'>('create');
const editingUser = ref<UserView | null>(null);

const columns = [
  { title: '用户名', dataIndex: 'username', key: 'username', width: 200, ellipsis: true },
  { title: '角色', dataIndex: 'role', key: 'role', width: 120 },
  { title: '创建时间', dataIndex: 'createdAt', key: 'createdAt' },
  { title: '最后修改', dataIndex: 'updatedAt', key: 'updatedAt' },
  { title: '操作', key: 'action', width: 160, fixed: 'right' },
];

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

async function handleSave(payload: UserFormSubmission): Promise<void> {
  if (payload.mode === 'create') {
    await runAction({
      action: () =>
        userApi.create({
          username: payload.username,
          password: payload.password,
          role: payload.role,
        }),
      successMessage: '用户创建成功',
      errorMessage: '创建用户失败',
      onSuccess: async () => {
        drawerVisible.value = false;
        await fetchUsers();
      },
    });
    return;
  }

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
  await runAction({
    action: () => userApi.update(payload.username, update),
    successMessage: '用户更新成功',
    errorMessage: '更新用户失败',
    onSuccess: async () => {
      drawerVisible.value = false;
      await fetchUsers();
    },
  });
}

async function handleDelete(record: UserView): Promise<void> {
  if (record.username === currentUsername.value) {
    message.warning('不能删除当前登录用户');
    return;
  }
  await runAction({
    action: () => userApi.remove(record.username),
    successMessage: '用户已删除',
    errorMessage: '删除用户失败',
    onSuccess: fetchUsers,
  });
}

onMounted(() => {
  void fetchUsers();
});
</script>

<style scoped>
.disabled-action {
  display: inline-block;
  cursor: not-allowed;
}
</style>
