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
          <a-form
            :model="setupForm"
            :rules="setupRules"
            layout="vertical"
            scroll-to-first-error
            @finish="handleSetup"
          >
            <a-form-item label="管理员用户名" name="username">
              <a-input
                v-model:value="setupForm.username"
                placeholder="3-32 位字母、数字、下划线或中划线"
                size="large"
                autocomplete="off"
              >
                <template #prefix><UserOutlined class="input-prefix-icon" /></template>
              </a-input>
            </a-form-item>
            <a-form-item label="密码" name="password">
              <a-input-password
                v-model:value="setupForm.password"
                placeholder="8-72 位，同时包含字母和数字"
                size="large"
                autocomplete="new-password"
              >
                <template #prefix><LockOutlined class="input-prefix-icon" /></template>
              </a-input-password>
              <PasswordStrengthMeter :password="setupForm.password" />
            </a-form-item>
            <a-form-item label="确认密码" name="confirmPassword">
              <a-input-password
                v-model:value="setupForm.confirmPassword"
                placeholder="请再次输入管理员密码"
                size="large"
                autocomplete="new-password"
              >
                <template #prefix><LockOutlined class="input-prefix-icon" /></template>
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
          <a-form
            :model="loginForm"
            layout="vertical"
            scroll-to-first-error
            @finish="handleLogin"
          >
            <a-form-item label="用户名" name="username" :rules="[{ required: true, message: '请输入用户名' }]">
              <a-input
                v-model:value="loginForm.username"
                placeholder="请输入用户名"
                size="large"
                autocomplete="username"
              >
                <template #prefix><UserOutlined class="input-prefix-icon" /></template>
              </a-input>
            </a-form-item>
            <a-form-item label="密码" name="password" :rules="[{ required: true, message: '请输入密码' }]">
              <a-input-password
                v-model:value="loginForm.password"
                placeholder="请输入密码"
                size="large"
                autocomplete="current-password"
              >
                <template #prefix><LockOutlined class="input-prefix-icon" /></template>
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
import { useRoute, useRouter } from 'vue-router';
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
import PasswordStrengthMeter from '../../components/PasswordStrengthMeter.vue';

const route = useRoute();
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

/** 解析登录后的安全站内跳转地址，拒绝协议相对路径等外部重定向。 */
function resolveRedirectTarget(): string {
  const raw = route.query.redirect;
  if (typeof raw === 'string' && /^\/(?!\/)/.test(raw)) {
    return raw;
  }
  return '/';
}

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
    await router.push(resolveRedirectTarget());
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
    await router.push(resolveRedirectTarget());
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
  align-items: center;
  justify-content: center;
  min-height: 100vh;
  padding: var(--space-6) var(--space-4);
  overflow: auto;
  background-color: var(--color-bg-page);
  background-image:
    radial-gradient(circle at 50% 0, var(--color-primary-soft) 0, transparent 48%),
    radial-gradient(var(--color-border-strong) 0.75px, transparent 0.75px);
  background-size: 100% 100%, 24px 24px;
}

.login-content {
  width: min(400px, 100%);
  margin: 0 auto;
}

.login-header {
  margin-bottom: var(--space-6);
  text-align: center;
}

.login-brand {
  margin-bottom: var(--space-2);
}

.logo-desc {
  margin-top: var(--space-2);
  font-size: var(--font-size-sm);
  letter-spacing: 0.04em;
  color: var(--color-text-tertiary);
}

.login-form-wrapper {
  padding: var(--space-7) var(--space-6);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-popover);
}

.setup-status {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 14px;
  padding: var(--space-7) 0;
  font-size: var(--font-size-base);
  color: var(--color-text-tertiary);
}

.setup-title {
  margin-bottom: var(--space-6);
  font-size: var(--font-size-lg);
  font-weight: 600;
  color: var(--color-text-heading);
  text-align: center;
}

.input-prefix-icon {
  color: var(--color-text-disabled);
}
</style>
