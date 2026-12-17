<template>
  <div class="login-container">
    <div class="login-content">
      <div class="login-header">
        <BrandLogo size="large" class="login-brand" />
        <div class="logo-desc">极简网关控制台</div>
      </div>

      <div class="login-form-wrapper">
        <!-- 初始化状态查询中，避免先闪现普通登录表单再切换到初始化表单 -->
        <div v-if="initialized === null" class="setup-status" role="status" aria-live="polite">
          <a-spin size="large" />
          <span>正在检查初始化状态...</span>
        </div>

        <!-- 未初始化：首次设置管理员账户 -->
        <template v-else-if="!initialized">
          <div class="setup-title">首次使用，请设置管理员账户</div>
          <a-form :model="setupForm" :rules="setupRules" layout="vertical" @finish="handleSetup">
            <a-form-item name="username">
              <a-input
                v-model:value="setupForm.username"
                placeholder="管理员用户名（3-32 位字母、数字、下划线或中划线）"
                size="large"
                autocomplete="off"
              >
                <template #prefix><UserOutlined style="color: rgba(0, 0, 0, 0.25)" /></template>
              </a-input>
            </a-form-item>
            <a-form-item name="password">
              <a-input-password
                v-model:value="setupForm.password"
                placeholder="密码（8-72 位，同时包含字母和数字）"
                size="large"
                autocomplete="new-password"
              >
                <template #prefix><LockOutlined style="color: rgba(0, 0, 0, 0.25)" /></template>
              </a-input-password>
            </a-form-item>
            <a-form-item name="confirmPassword">
              <a-input-password
                v-model:value="setupForm.confirmPassword"
                placeholder="确认密码"
                size="large"
                autocomplete="new-password"
              >
                <template #prefix><LockOutlined style="color: rgba(0, 0, 0, 0.25)" /></template>
              </a-input-password>
            </a-form-item>
            <a-form-item>
              <a-button type="primary" html-type="submit" size="large" block :loading="loading">
                初始化并登录
              </a-button>
            </a-form-item>
          </a-form>
        </template>

        <!-- 已初始化：正常登录 -->
        <template v-else>
          <a-form :model="loginForm" layout="vertical" @finish="handleLogin">
            <a-form-item name="username" :rules="[{ required: true, message: '请输入用户名' }]">
              <a-input
                v-model:value="loginForm.username"
                placeholder="用户名"
                size="large"
                autocomplete="username"
              >
                <template #prefix><UserOutlined style="color: rgba(0, 0, 0, 0.25)" /></template>
              </a-input>
            </a-form-item>
            <a-form-item name="password" :rules="[{ required: true, message: '请输入密码' }]">
              <a-input-password
                v-model:value="loginForm.password"
                placeholder="密码"
                size="large"
                autocomplete="current-password"
              >
                <template #prefix><LockOutlined style="color: rgba(0, 0, 0, 0.25)" /></template>
              </a-input-password>
            </a-form-item>
            <a-form-item>
              <a-checkbox v-model:checked="loginForm.remember">自动登录</a-checkbox>
            </a-form-item>
            <a-form-item>
              <a-button type="primary" html-type="submit" size="large" block :loading="loading">
                登录
              </a-button>
            </a-form-item>
          </a-form>
        </template>
      </div>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { UserOutlined, LockOutlined } from '@ant-design/icons-vue';
import { authApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { useUserStore } from '../../stores/user';
import {
  createConfirmPasswordRule,
  createPasswordRule,
} from '../../utils/passwordValidation';
import BrandLogo from '../../components/BrandLogo.vue';

const router = useRouter();
const userStore = useUserStore();
const loading = ref(false);
// null 表示正在查询初始化状态，避免普通登录表单短暂闪现
const initialized = ref<boolean | null>(null);

const loginForm = reactive({
  username: '',
  password: '',
  // 默认不勾选"自动登录":勾选后 token 有效期长达 7 天,放大 localStorage 泄露
  // 与中间人嗅探的暴露窗口;未勾选仅 1 小时会话。
  remember: false,
});

const setupForm = reactive({
  username: '',
  password: '',
  confirmPassword: '',
});

const setupRules = {
  username: [
    { required: true, message: '请输入管理员用户名', trigger: 'blur' },
    {
      pattern: /^[A-Za-z0-9_-]{3,32}$/,
      message: '用户名须为 3-32 位，且只能包含字母、数字、下划线和中划线',
      trigger: 'blur',
    },
  ],
  password: [createPasswordRule(true)],
  confirmPassword: [createConfirmPasswordRule(() => setupForm.password)],
};

// 挂载时检查初始化状态
onMounted(async () => {
  try {
    const res = await authApi.setupStatus();
    initialized.value = res.initialized;
  } catch {
    // 查询失败按已初始化处理展示登录表单，避免阻塞控制台访问
    initialized.value = true;
  }
});

const handleLogin = async () => {
  loading.value = true;
  try {
    const res = await authApi.login(loginForm);
    userStore.updateCurrentUser(res.user);
    localStorage.setItem('token', res.token);
    userStore.initialized = true;
    message.success('登录成功');
    router.push('/');
  } catch (error) {
    message.error(getErrorMessage(error, '登录失败，请检查账号密码'));
  } finally {
    loading.value = false;
  }
};

const handleSetup = async () => {
  loading.value = true;
  try {
    const res = await authApi.setupInit({
      username: setupForm.username,
      password: setupForm.password,
    });
    userStore.updateCurrentUser(res.user);
    localStorage.setItem('token', res.token);
    userStore.initialized = true;
    message.success('初始化成功，已自动登录');
    router.push('/');
  } catch (error) {
    message.error(getErrorMessage(error, '初始化失败'));
  } finally {
    loading.value = false;
  }
};
</script>

<style scoped>
.login-container {
  display: flex;
  flex-direction: column;
  min-height: 100vh;
  padding: 24px 16px;
  box-sizing: border-box;
  overflow: auto;
  background: radial-gradient(circle at top, #eef4ff 0, #f0f2f5 42%, #eef1f6 100%);
  justify-content: center;
  align-items: center;
}

.login-content {
  width: min(368px, 100%);
  margin: 0 auto;
}

.login-header {
  text-align: center;
  margin-bottom: 32px;
}

.login-brand {
  margin-bottom: 12px;
}

.logo-desc {
  font-size: 14px;
  color: var(--color-text-tertiary);
  margin-top: 12px;
}

.login-form-wrapper {
  background: var(--color-bg-container);
  padding: 32px 24px;
  border-radius: 12px;
  border: 1px solid rgba(15, 23, 42, 0.04);
  box-shadow:
    0 12px 32px rgba(15, 23, 42, 0.08),
    0 2px 8px rgba(15, 23, 42, 0.04);
}

.setup-status {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 14px;
  padding: 32px 0;
  font-size: 14px;
  color: var(--color-text-tertiary);
}

.setup-title {
  text-align: center;
  font-size: 16px;
  font-weight: 600;
  color: var(--color-text-heading);
  margin-bottom: 24px;
}
</style>
