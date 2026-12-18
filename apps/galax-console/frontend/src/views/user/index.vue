<template>
  <div>
    <PageHeader title="用户管理">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="新增用户"
          @click="showCreateDrawer"
        />
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchUsers"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="用户名">
          <a-input
            v-model:value="filterState.name"
            placeholder="请输入用户名"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="角色">
          <a-select
            v-model:value="filterState.role"
            placeholder="全部角色"
            allow-clear
            :options="roleOptions"
            @change="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchUsers" />
    <TableSkeleton
      v-else-if="loading && users.length === 0"
      :columns="columns.length"
      :rows="5"
    />
    <template v-else>
      <ListSummaryBar
        :count="filteredUsers.length"
        :filters="activeFilters"
        @remove="handleRemoveFilter"
        @clear="handleReset"
      />
      <a-table
        :columns="columns"
        :data-source="filteredUsers"
        :loading="loading"
        row-key="username"
        size="middle"
        table-layout="fixed"
        bordered
        :pagination="pagination"
      >
      <template #emptyText>
        <TableEmptyState
          :title="emptyTitle"
          :description="emptyDescription"
          :action-text="activeFilters.length > 0 ? '重置筛选' : '新增用户'"
          @action="handleEmptyAction"
        />
      </template>

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'username'">
          <EllipsisText :text="record.username" mono />
        </template>
        <template v-else-if="column.key === 'role'">
          <StatusTag :tone="record.role === 'admin' ? 'warning' : 'primary'">
            {{ record.role === 'admin' ? '管理员' : '普通用户' }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'createdAt'">
          <EllipsisText :text="formatDateTimeSeconds(record.createdAt)" mono />
        </template>
        <template v-else-if="column.key === 'updatedAt'">
          <EllipsisText :text="formatDateTimeSeconds(record.updatedAt)" mono />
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
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { useUserStore } from '../../stores/user';
import ActionIconButton from '../../components/ActionIconButton.vue';
import PageHeader from '../../components/PageHeader.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import FilterBar from '../../components/FilterBar.vue';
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
type UserRoleFilter = 'admin' | 'user';

interface UserListFilter {
  name: string;
  role: UserRoleFilter | undefined;
}

const roleOptions: Array<{ label: string; value: UserRoleFilter }> = [
  { label: '管理员', value: 'admin' },
  { label: '普通用户', value: 'user' },
];

function normalizeRole(raw: string | undefined): UserRoleFilter | undefined {
  if (raw === 'admin' || raw === 'user') {
    return raw;
  }
  return undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<UserListFilter>({
  initial: { name: '', role: undefined },
  codec: {
    decode: (query) => ({
      name: readQueryString(query, 'name'),
      role: normalizeRole(readQueryOptionalString(query, 'role')),
    }),
    encode: (filter) => ({ name: filter.name, role: filter.role }),
    keys: ['name', 'role'],
  },
});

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

const filteredUsers = computed(() => {
  const filter = appliedFilter.value;
  const name = filter.name.trim().toLowerCase();
  return users.value.filter((user) => {
    if (name && !user.username.toLowerCase().includes(name)) {
      return false;
    }
    if (filter.role && user.role !== filter.role) {
      return false;
    }
    return true;
  });
});

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.name.trim()) {
    list.push({ id: 'name', label: '用户名', value: filter.name.trim() });
  }
  if (filter.role) {
    list.push({
      id: 'role',
      label: '角色',
      value: filter.role === 'admin' ? '管理员' : '普通用户',
    });
  }
  return list;
});

const emptyTitle = computed(() =>
  users.value.length === 0 ? '暂无用户' : '没有匹配的用户'
);

const emptyDescription = computed(() =>
  users.value.length === 0
    ? '新增用户后，可分配管理员或普通用户角色。'
    : '调整筛选条件后重试。'
);

function handleRemoveFilter(id: string): void {
  if (id === 'name') {
    patchApplied({ name: '' });
  } else if (id === 'role') {
    patchApplied({ role: undefined });
  }
}

function handleEmptyAction(): void {
  if (activeFilters.value.length > 0) {
    handleReset();
  } else {
    showCreateDrawer();
  }
}

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '用户名', dataIndex: 'username', key: 'username', width: '25%', ellipsis: true },
  { title: '角色', dataIndex: 'role', key: 'role', width: '12%' },
  { title: '创建时间', dataIndex: 'createdAt', key: 'createdAt', width: '22%', ellipsis: true },
  { title: '最后修改', dataIndex: 'updatedAt', key: 'updatedAt', width: '22%', ellipsis: true },
  { title: '操作', key: 'action', width: '13%' },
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
