<template>
  <div class="login-container">
    <div class="login-content">
      <div class="login-header">
        <div class="logo-wrapper">
          <img src="/favicon.svg" class="logo-img-login" alt="logo" />
          <span class="logo-title">alax</span>
        </div>
        <div class="logo-desc">极简网关控制台</div>
      </div>

      <div class="login-form-wrapper">
        <!-- 未初始化:首次设置管理员密码 -->
        <template v-if="!initialized">
          <div class="setup-title">首次使用,请设置管理员账户</div>
          <a-form :model="setupForm" @finish="handleSetup" layout="vertical">
            <a-form-item name="username" :rules="[{ required: true, message: '请输入用户名' }]">
              <a-input v-model:value="setupForm.username" placeholder="管理员用户名(3-32 位字母数字)" size="large" autocomplete="off">
                <template #prefix><UserOutlined style="color: rgba(0,0,0,.25)" /></template>
              </a-input>
            </a-form-item>
            <a-form-item name="password" :rules="[{ required: true, message: '请输入密码' }]">
              <a-input-password v-model:value="setupForm.password" placeholder="密码(≥8 位,含字母和数字)" size="large" autocomplete="new-password">
                <template #prefix><LockOutlined style="color: rgba(0,0,0,.25)" /></template>
              </a-input-password>
            </a-form-item>
            <a-form-item name="confirmPassword" :rules="[{ required: true, message: '请确认密码' }]">
              <a-input-password v-model:value="setupForm.confirmPassword" placeholder="确认密码" size="large">
                <template #prefix><LockOutlined style="color: rgba(0,0,0,.25)" /></template>
              </a-input-password>
            </a-form-item>
            <a-form-item>
              <a-button type="primary" html-type="submit" size="large" block :loading="loading">
                初始化并登录
              </a-button>
            </a-form-item>
          </a-form>
        </template>

        <!-- 已初始化:正常登录 -->
        <template v-else>
          <a-form :model="loginForm" @finish="handleLogin" layout="vertical">
            <a-form-item name="username" :rules="[{ required: true, message: '请输入用户名' }]">
              <a-input v-model:value="loginForm.username" placeholder="用户名" size="large" autocomplete="off">
                <template #prefix><UserOutlined style="color: rgba(0,0,0,.25)" /></template>
              </a-input>
            </a-form-item>
            <a-form-item name="password" :rules="[{ required: true, message: '请输入密码' }]">
              <a-input-password v-model:value="loginForm.password" placeholder="密码" size="large" autocomplete="current-password">
                <template #prefix><LockOutlined style="color: rgba(0,0,0,.25)" /></template>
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
import request from '../../utils/request';
import { useUserStore } from '../../stores/user';

const router = useRouter();
const userStore = useUserStore();
const loading = ref(false);
const initialized = ref(true); // 默认显示登录,fetch 后更新

// 挂载时检查初始化状态
onMounted(async () => {
  try {
    const res = await request.get('/setup/status') as any;
    initialized.value = res.initialized;
  } catch {
    // 查询失败默认显示登录(后端不可达时不阻塞)
  }
});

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

const handleLogin = async () => {
  loading.value = true;
  try {
    const res = await request.post('/session/login', loginForm) as any;
    userStore.updateCurrentUser(res.user);
    localStorage.setItem('token', res.token);
    userStore.initialized = true;
    message.success('登录成功');
    router.push('/');
  } catch (error: any) {
    const msg = error?.response?.data?.message || '登录失败，请检查账号密码';
    message.error(msg);
  } finally {
    loading.value = false;
  }
};

const handleSetup = async () => {
  if (setupForm.password !== setupForm.confirmPassword) {
    message.error('两次输入的密码不一致');
    return;
  }
  loading.value = true;
  try {
    const res = await request.post('/setup/init', {
      username: setupForm.username,
      password: setupForm.password,
    }) as any;
    userStore.updateCurrentUser(res.user);
    localStorage.setItem('token', res.token);
    userStore.initialized = true;
    message.success('初始化成功,已自动登录');
    router.push('/');
  } catch (error: any) {
    const msg = error?.response?.data?.message || '初始化失败';
    message.error(msg);
  } finally {
    loading.value = false;
  }
};
</script>

<style scoped>
.login-container {
  display: flex;
  flex-direction: column;
  height: 100vh;
  overflow: auto;
  background: #f0f2f5;
  justify-content: center;
  align-items: center;
}

.login-content {
  width: 368px;
  margin: 0 auto;
}

.login-header {
  text-align: center;
  margin-bottom: 40px;
}

.logo-wrapper {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0px;
  margin-bottom: 12px;
}

.logo-img-login {
  width: 36px;
  height: 36px;
  flex: none;
}

.logo-title {
  font-size: 33px;
  font-weight: 600;
  color: #2c3e50;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  letter-spacing: -0.3px;
  margin-left: 4px;
}

.logo-desc {
  font-size: 14px;
  color: rgba(0, 0, 0, 0.45);
  margin-top: 12px;
}

.login-form-wrapper {
  background: #fff;
  padding: 32px 24px;
  border-radius: 8px;
  box-shadow: 0 2px 8px rgba(0, 0, 0, 0.08);
}

.setup-title {
  text-align: center;
  font-size: 16px;
  font-weight: 500;
  color: #2c3e50;
  margin-bottom: 24px;
}
</style>
