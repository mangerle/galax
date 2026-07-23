<template>
  <div>
    <a-form-item label="用户账号密码列表">
      <div v-for="(item, index) in formState.users" :key="index" style="display: flex; gap: 8px; margin-bottom: 8px">
        <a-input v-model:value="item.username" placeholder="用户名 (例如 admin)" @change="syncFormToYaml" />
        <a-input-password v-model:value="item.password" placeholder="密码 (例如 securepass123)" @change="syncFormToYaml" />
        <a-input v-model:value="item.client_id" placeholder="Client ID (例如 user-01，可选)" @change="syncFormToYaml" />
        <a-button danger type="text" @click="removeUser(index)">删除</a-button>
      </div>
      <a-button type="dashed" block @click="addUser">+ 添加用户账号</a-button>
    </a-form-item>

    <a-form-item label="WWW-Authenticate Realm 名称">
      <a-input v-model:value="formState.realm" placeholder="默认: Galax Realm" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入下游用户名 Header">
      <a-input v-model:value="formState.inject_user_header" placeholder="例如 X-Consumer-Username (留空则不注入)" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入下游 Client ID Header">
      <a-input v-model:value="formState.inject_client_header" placeholder="例如 X-Consumer-Id (留空则不注入)" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="剥离 Authorization 头">
      <a-switch v-model:checked="formState.hide_credentials" @change="syncFormToYaml" />
      <span style="margin-left: 8px; color: rgba(0,0,0,0.45)">转发给上游服务前自动从 Header 中剥离 Authorization 凭证</span>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface UserItem {
  username: string;
  password: string;
  client_id?: string;
}

const formState = reactive({
  users: [] as UserItem[],
  realm: 'Galax Realm',
  inject_user_header: 'X-Consumer-Username',
  inject_client_header: 'X-Consumer-Id',
  hide_credentials: true,
});

const addUser = () => {
  formState.users.push({ username: '', password: '', client_id: '' });
  syncFormToYaml();
};

const removeUser = (index: number) => {
  formState.users.splice(index, 1);
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.users = Array.isArray(obj?.users) ? obj.users : [];
    formState.realm = obj?.realm || 'Galax Realm';
    formState.inject_user_header = obj?.inject_user_header || '';
    formState.inject_client_header = obj?.inject_client_header || '';
    formState.hide_credentials = obj?.hide_credentials !== false;
  } catch (e) {
    // Keep current form state if YAML parsing fails
  }
};

const syncFormToYaml = () => {
  // 过滤掉完全未填写的空行，确保 YAML 清洁
  const activeUsers = formState.users.filter((u) => u.username.trim() !== '' || u.password.trim() !== '');

  const payload: any = {
    users: activeUsers.map((u) => {
      const userObj: any = { username: u.username, password: u.password };
      if (u.client_id) userObj.client_id = u.client_id;
      return userObj;
    }),
    realm: formState.realm || 'Galax Realm',
    hide_credentials: formState.hide_credentials,
  };
  if (formState.inject_user_header) {
    payload.inject_user_header = formState.inject_user_header;
  }
  if (formState.inject_client_header) {
    payload.inject_client_header = formState.inject_client_header;
  }

  emit('update:modelValue', jsYaml.dump(payload));
};

watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      if (formState.users.length === 0) {
        // 新建时初始化一行空白输入框（包含 placeholder 格式引导，但无预填充值）
        formState.users.push({ username: '', password: '', client_id: '' });
      }
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);
</script>
