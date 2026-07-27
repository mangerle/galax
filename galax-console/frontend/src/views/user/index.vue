<template>
  <div>
    <div class="page-header">
      <h2 class="page-title">用户管理</h2>
      <a-button type="primary" @click="showCreateModal">
        <template #icon><PlusOutlined /></template>
        新增用户
      </a-button>
    </div>

    <a-table
      :columns="columns"
      :data-source="users"
      :loading="loading"
      row-key="username"
      :pagination="false"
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
            <a @click="showEditModal(record)">编辑</a>
            <a-popconfirm
              title="确定删除该用户?"
              ok-text="删除"
              cancel-text="取消"
              @confirm="handleDelete(record)"
              :disabled="record.username === currentUsername"
            >
              <a :style="{ color: record.username === currentUsername ? '#ccc' : 'red' }">删除</a>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 新增用户弹窗 -->
    <a-modal v-model:open="createVisible" title="新增用户" @ok="handleCreate" :confirm-loading="submitting">
      <a-form :model="createForm" layout="vertical">
        <a-form-item label="用户名" required>
          <a-input v-model:value="createForm.username" placeholder="3-32 位字母、数字、下划线或中划线" autocomplete="off" />
        </a-form-item>
        <a-form-item label="密码" required>
          <a-input-password v-model:value="createForm.password" placeholder="≥8 位,含字母和数字" autocomplete="new-password" />
        </a-form-item>
        <a-form-item label="角色" required>
          <a-select v-model:value="createForm.role">
            <a-select-option value="admin">管理员</a-select-option>
            <a-select-option value="user">普通用户</a-select-option>
          </a-select>
        </a-form-item>
      </a-form>
    </a-modal>

    <!-- 编辑用户弹窗 -->
    <a-modal v-model:open="editVisible" title="编辑用户" @ok="handleEdit" :confirm-loading="submitting">
      <a-form :model="editForm" layout="vertical">
        <a-form-item label="用户名">
          <a-input :value="editForm.username" disabled />
        </a-form-item>
        <a-form-item label="新密码(留空则不修改)">
          <a-input-password v-model:value="editForm.password" placeholder="≥8 位,含字母和数字" />
        </a-form-item>
        <a-form-item label="角色">
          <a-select v-model:value="editForm.role">
            <a-select-option value="admin">管理员</a-select-option>
            <a-select-option value="user">普通用户</a-select-option>
          </a-select>
        </a-form-item>
      </a-form>
    </a-modal>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { PlusOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import { useUserStore } from '../../stores/user';

const userStore = useUserStore();
const currentUsername = userStore.currentUser.username;

const loading = ref(false);
const submitting = ref(false);
const users = ref<any[]>([]);
const createVisible = ref(false);
const editVisible = ref(false);

const columns = [
  { title: '用户名', dataIndex: 'username', key: 'username' },
  { title: '角色', dataIndex: 'role', key: 'role' },
  { title: '创建时间', dataIndex: 'createdAt', key: 'createdAt' },
  { title: '最后修改', dataIndex: 'updatedAt', key: 'updatedAt' },
  { title: '操作', key: 'action', width: 150 },
];

const createForm = reactive({
  username: '',
  password: '',
  role: 'user',
});

const editForm = reactive({
  username: '',
  password: '',
  role: 'user',
});
// 编辑弹窗打开时的原始角色,用于判断 role 是否变更
const editOriginalRole = ref('user');

const formatTime = (ts: number) => {
  if (!ts) return '-';
  return new Date(ts * 1000).toLocaleString('zh-CN');
};

const fetchUsers = async () => {
  loading.value = true;
  try {
    const res = await request.get('/users') as any;
    users.value = res || [];
  } catch (error: any) {
    const msg = error?.response?.data?.message || '加载用户列表失败';
    message.error(msg);
  } finally {
    loading.value = false;
  }
};

const showCreateModal = () => {
  createForm.username = '';
  createForm.password = '';
  createForm.role = 'user';
  createVisible.value = true;
};

const handleCreate = async () => {
  submitting.value = true;
  try {
    await request.post('/users', createForm);
    message.success('用户创建成功');
    createVisible.value = false;
    fetchUsers();
  } catch (error: any) {
    const msg = error?.response?.data?.message || '创建用户失败';
    message.error(msg);
  } finally {
    submitting.value = false;
  }
};

const showEditModal = (record: any) => {
  editForm.username = record.username;
  editForm.password = '';
  editForm.role = record.role;
  editOriginalRole.value = record.role;
  editVisible.value = true;
};

const handleEdit = async () => {
  submitting.value = true;
  try {
    // 仅发送变更字段,避免未改 role 时误刷 updated_at
    const payload: any = {};
    if (editForm.password) {
      payload.password = editForm.password;
    }
    if (editForm.role !== editOriginalRole.value) {
      payload.role = editForm.role;
    }
    if (!payload.password && !payload.role) {
      message.info('未做任何修改');
      return;
    }
    await request.put(`/users/${editForm.username}`, payload);
    message.success('用户更新成功');
    editVisible.value = false;
    fetchUsers();
  } catch (error: any) {
    const msg = error?.response?.data?.message || '更新用户失败';
    message.error(msg);
  } finally {
    submitting.value = false;
  }
};

const handleDelete = async (record: any) => {
  try {
    await request.delete(`/users/${record.username}`);
    message.success('用户已删除');
    fetchUsers();
  } catch (error: any) {
    const msg = error?.response?.data?.message || '删除用户失败';
    message.error(msg);
  }
};

onMounted(() => {
  fetchUsers();
});
</script>

<style scoped>
.page-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 16px;
}

.page-title {
  margin: 0;
  font-size: 20px;
  font-weight: 600;
}
</style>
