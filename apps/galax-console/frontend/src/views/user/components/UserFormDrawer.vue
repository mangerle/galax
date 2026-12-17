<template>
  <AppDrawer
    ref="drawerRef"
    :open="open"
    :title="mode === 'create' ? '新增用户' : '编辑用户'"
    :width="480"
    :dirty="isDirty"
    :submitting="submitting"
    @close="emit('close')"
  >
    <a-form
      ref="formRef"
      :model="formState"
      :rules="rules"
      layout="vertical"
      scroll-to-first-error
    >
      <a-form-item label="用户名" name="username">
        <a-input
          v-model:value="formState.username"
          placeholder="3-32 位字母、数字、下划线或中划线"
          autocomplete="off"
          :disabled="mode === 'edit'"
        />
      </a-form-item>
      <a-form-item
        :label="mode === 'edit' ? '新密码（留空则不修改）' : '密码'"
        name="password"
      >
        <a-input-password
          v-model:value="formState.password"
          :placeholder="passwordHint"
          autocomplete="new-password"
        />
      </a-form-item>
      <a-form-item label="角色" name="role">
        <a-select v-model:value="formState.role">
          <a-select-option value="admin">管理员</a-select-option>
          <a-select-option value="user">普通用户</a-select-option>
        </a-select>
      </a-form-item>
    </a-form>

    <template #extra>
      <a-space>
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">
          {{ mode === 'create' ? '创建用户' : '保存修改' }}
        </a-button>
      </a-space>
    </template>
  </AppDrawer>
</template>

<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import {
  createPasswordRule,
  PASSWORD_HINT,
} from '../../../utils/passwordValidation';
import type { UserView } from '../../../types/console';

export interface UserFormSubmission {
  mode: 'create' | 'edit';
  username: string;
  password: string;
  role: 'admin' | 'user';
}

const props = withDefaults(
  defineProps<{
    open: boolean;
    mode: 'create' | 'edit';
    record: UserView | null;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: UserFormSubmission): void;
}>();

const formRef = ref();
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const formState = reactive({
  username: '',
  password: '',
  role: 'user' as 'admin' | 'user',
});
const passwordHint = PASSWORD_HINT;
const { isDirty, resetBaseline } = useFormDirty(() => formState);

const rules = computed(() => ({
  username: [
    { required: true, message: '请输入用户名', trigger: 'blur' },
    {
      pattern: /^[A-Za-z0-9_-]{3,32}$/,
      message: '用户名须为 3-32 位，且只能包含字母、数字、下划线和中划线',
      trigger: 'blur',
    },
  ],
  password: [createPasswordRule(props.mode === 'create', '请输入密码')],
  role: [{ required: true, message: '请选择角色', trigger: 'change' }],
}));

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    if (mode === 'edit' && record) {
      formState.username = record.username;
      formState.password = '';
      formState.role = record.role;
    } else {
      formState.username = '';
      formState.password = '';
      formState.role = 'user';
    }
    resetBaseline();
  },
  { immediate: true }
);

const requestClose = () => {
  drawerRef.value?.requestClose();
};

const handleSubmit = async () => {
  try {
    await formRef.value.validate();
  } catch {
    return;
  }
  emit('submit', {
    mode: props.mode,
    username: formState.username.trim(),
    password: formState.password,
    role: formState.role,
  });
};
</script>
