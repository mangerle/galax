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
        <a-form :model="formState" @finish="handleFinish" layout="vertical">
          <a-form-item name="username" :rules="[{ required: true, message: '请输入用户名' }]">
            <a-input v-model:value="formState.username" placeholder="用户名: admin" size="large">
              <template #prefix>
                <UserOutlined style="color: rgba(0,0,0,.25)" />
              </template>
            </a-input>
          </a-form-item>
          <a-form-item name="password" :rules="[{ required: true, message: '请输入密码' }]">
            <a-input-password v-model:value="formState.password" placeholder="密码" size="large">
              <template #prefix>
                <LockOutlined style="color: rgba(0,0,0,.25)" />
              </template>
            </a-input-password>
          </a-form-item>
          <a-form-item>
            <a-checkbox v-model:checked="formState.remember">自动登录</a-checkbox>
            <a class="login-forgot" href="" @click.prevent>忘记密码</a>
          </a-form-item>
          <a-form-item>
            <a-button type="primary" html-type="submit" size="large" block :loading="loading">
              登录
            </a-button>
          </a-form-item>
        </a-form>
      </div>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive, ref } from 'vue';
import { useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { UserOutlined, LockOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import { useUserStore } from '../../stores/user';

const router = useRouter();
const userStore = useUserStore();
const loading = ref(false);

const formState = reactive({
  username: 'admin',
  password: '',
  remember: true,
});

const handleFinish = async (values: any) => {
  loading.value = true;
  try {
    const res = await request.post('/session/login', values) as any;
    userStore.updateCurrentUser(res.user);
    localStorage.setItem('token', res.token);
    message.success('登录成功');
    router.push('/');
  } catch (error: any) {
    const msg = error?.response?.data?.message || '登录失败，请检查账号密码';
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

.login-forgot {
  float: right;
  color: #1890ff;
}
</style>
