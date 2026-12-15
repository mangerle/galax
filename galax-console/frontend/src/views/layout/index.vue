<template>
  <a-layout style="height: 100vh; overflow: hidden">
    <!-- 顶部 Header 导航栏 -->
    <a-layout-header class="header">
      <!-- 左侧 Logo 区 (固定宽度 200px 永不折叠，显示 Galax 文本，与侧边栏对齐) -->
      <div class="logo-area" style="width: 200px">
        <div class="logo">
          <img src="/favicon.svg" class="logo-img" alt="logo" />
          <span class="logo-text">alax</span>
        </div>
      </div>
      
      <div class="right-actions">
        <!-- 运行态查询目标选择器：仅独立部署控制台展示，嵌入式模式查询本节点运行态 -->
        <div v-if="nodeStore.consoleMode === 'standalone'" class="node-selector">
          <a-select
            :value="nodeStore.selectedNodeId"
            size="small"
            style="width: 230px"
            :loading="nodeStore.loading"
            @change="handleNodeChange"
          >
            <a-select-option value="auto">自动（最近在线节点）</a-select-option>
            <a-select-option value="cluster">集群总览（聚合在线节点）</a-select-option>
            <a-select-option
              v-for="node in nodeStore.nodes"
              :key="node.nodeId"
              :value="node.nodeId"
            >
              {{ node.online ? '在线' : '离线' }} · {{ node.name }} ({{ node.nodeId }})
            </a-select-option>
          </a-select>
        </div>

        <!-- 顶部右侧 Github 图标 -->
        <a href="https://github.com/mangerle/galax" target="_blank" class="action-item">
          <GithubOutlined style="font-size: 18px" />
        </a>
        
        <!-- 用户信息下拉头像 -->
        <a-dropdown :trigger="['click']">
          <span class="action-item user-info">
            <a-avatar
              size="small"
              :src="userStore.currentUser.avatarUrl || undefined"
            >{{ userStore.currentUser.displayName.charAt(0) }}</a-avatar>
            <span class="username">{{ userStore.currentUser.displayName }}</span>
          </span>
          <template #overlay>
            <a-menu @click="handleMenuClick">
              <a-menu-item key="changePassword">
                <template #icon><LockOutlined /></template>
                修改密码
              </a-menu-item>
              <a-menu-item key="logout">
                <template #icon><LogoutOutlined /></template>
                安全退出
              </a-menu-item>
            </a-menu>
          </template>
        </a-dropdown>
      </div>
    </a-layout-header>

    <a-layout style="height: calc(100vh - 64px); overflow: hidden">
      <!-- 左侧 Sider 侧边栏 (只折叠菜单栏，宽度在 200px 和 56px 之间变化) -->
      <a-layout-sider
        v-model:collapsed="collapsed"
        :trigger="null"
        collapsible
        width="200"
        collapsedWidth="56"
        style="background: #fff; position: relative; height: 100%"
      >
        <!-- 悬浮圆形折叠按钮 (垂直定位下移到第一个菜单项即监控面板的中心点，高还原骑缝吸附) -->
        <div class="sider-trigger" @click="toggleCollapse">
          <RightOutlined v-if="collapsed" />
          <LeftOutlined v-else />
        </div>

        <a-menu
          v-model:selectedKeys="selectedKeys"
          mode="inline"
          style="height: 100%; border-right: 0; padding-top: 8px; overflow-y: auto; overflow-x: hidden"
          @click="handleMenuSelect"
        >
          <a-menu-item v-for="menu in menuItems" :key="menu.path">
            <template #icon>
              <component :is="menu.icon" />
            </template>
            <span>{{ menu.title }}</span>
          </a-menu-item>
        </a-menu>
      </a-layout-sider>

      <!-- 右侧主体内容区域 -->
      <a-layout style="padding: 24px; height: 100%; overflow: hidden">
        <a-layout-content
          style="background: #fff; padding: 24px; margin: 0; height: 100%; border-radius: 8px; box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05); overflow-y: auto"
        >
          <router-view :key="routeViewKey" />
        </a-layout-content>
      </a-layout>
    </a-layout>

    <!-- 当前登录用户自助修改密码弹窗 -->
    <a-modal
      v-model:open="passwordModalVisible"
      title="修改密码"
      :confirm-loading="passwordSubmitting"
      @ok="handlePasswordSubmit"
      @cancel="closePasswordModal"
    >
      <a-form ref="passwordFormRef" :model="passwordForm" layout="vertical">
        <a-form-item
          label="原密码"
          name="oldPassword"
          :rules="[{ required: true, message: '请输入原密码' }]"
        >
          <a-input-password
            v-model:value="passwordForm.oldPassword"
            placeholder="请输入当前密码"
            autocomplete="current-password"
          />
        </a-form-item>
        <a-form-item
          label="新密码"
          name="newPassword"
          :rules="[
            { required: true, message: '请输入新密码' },
            { min: 8, max: 72, message: '密码长度须为 8-72 位' },
            { pattern: /^(?=.*[A-Za-z])(?=.*\d).+$/, message: '密码必须同时包含字母和数字' }
          ]"
        >
          <a-input-password
            v-model:value="passwordForm.newPassword"
            placeholder="8-72 位，必须同时包含字母和数字"
            autocomplete="new-password"
          />
        </a-form-item>
        <a-form-item
          label="确认新密码"
          name="confirmPassword"
          :rules="[{ validator: validateConfirmPassword, trigger: 'change' }]"
        >
          <a-input-password
            v-model:value="passwordForm.confirmPassword"
            placeholder="请再次输入新密码"
            autocomplete="new-password"
          />
        </a-form-item>
      </a-form>
    </a-modal>
  </a-layout>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, reactive, ref } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { useNodeStore } from '../../stores/node';
import { useUserStore } from '../../stores/user';
import { message } from 'ant-design-vue';
import { authApi, userApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import {
  GithubOutlined,
  LockOutlined,
  LogoutOutlined,
  DashboardOutlined,
  UnorderedListOutlined,
  DeploymentUnitOutlined,
  GlobalOutlined,
  SafetyCertificateOutlined,
  WindowsOutlined,
  SettingOutlined,
  LeftOutlined,
  RightOutlined,
  ApiOutlined,
  CloudServerOutlined,
  TeamOutlined
} from '@ant-design/icons-vue';

// 菜单图标映射表
const iconMap: Record<string, any> = {
  DashboardOutlined,
  UnorderedListOutlined,
  DeploymentUnitOutlined,
  GlobalOutlined,
  SafetyCertificateOutlined,
  WindowsOutlined,
  SettingOutlined,
  ApiOutlined,
  CloudServerOutlined,
  TeamOutlined
};

const route = useRoute();
const router = useRouter();
const userStore = useUserStore();
const nodeStore = useNodeStore();

const collapsed = ref(false);
let nodeRefreshTimer: ReturnType<typeof setInterval> | null = null;

const routeViewKey = computed(
  () => `${route.fullPath}::${nodeStore.selectedNodeId}`
);

const handleNodeChange = (value: unknown) => {
  if (typeof value === 'string') {
    nodeStore.setSelected(value);
  }
};

onMounted(() => {
  void nodeStore.fetchNodes();
  nodeRefreshTimer = setInterval(() => {
    void nodeStore.fetchNodes();
  }, 30000);
});

onUnmounted(() => {
  if (nodeRefreshTimer !== null) {
    clearInterval(nodeRefreshTimer);
    nodeRefreshTimer = null;
  }
});

const toggleCollapse = () => {
  collapsed.value = !collapsed.value;
};

// 使用 computed 实时关联当前路由（详情页优先高亮其归属菜单 activeMenu），确保刷新与跳转时侧边栏高亮完全同步
const selectedKeys = computed({
  get: () => [(route.meta?.activeMenu as string) || route.path],
  set: () => {}
});

// 提取需要在侧边栏显示的菜单项
const menuItems = computed(() => {
  const rootRoute = router.options.routes.find((r) => r.path === '/');
  if (!rootRoute || !rootRoute.children) return [];
  
  return rootRoute.children
    .filter((child) => !child.meta?.hidden)
    .filter((child) => !child.meta?.requireAdmin || userStore.isAdmin())
    .map((child) => ({
      path: `/${child.path}`,
      title: child.meta?.title as string,
      icon: iconMap[child.meta?.icon as string] || SettingOutlined
    }));
});

const handleMenuSelect = ({ key }: { key: string }) => {
  router.push(key);
};

const passwordModalVisible = ref(false);
const passwordSubmitting = ref(false);
const passwordFormRef = ref();
const passwordForm = reactive({
  oldPassword: '',
  newPassword: '',
  confirmPassword: '',
});

const validateConfirmPassword = (_: unknown, value: string): Promise<void> => {
  if (!value) {
    return Promise.reject('请再次输入新密码');
  }
  if (value !== passwordForm.newPassword) {
    return Promise.reject('两次输入的新密码不一致');
  }
  return Promise.resolve();
};

const closePasswordModal = () => {
  passwordModalVisible.value = false;
  passwordForm.oldPassword = '';
  passwordForm.newPassword = '';
  passwordForm.confirmPassword = '';
};

const handlePasswordSubmit = async () => {
  try {
    await passwordFormRef.value.validate();
  } catch {
    return;
  }
  passwordSubmitting.value = true;
  try {
    await userApi.changeOwnPassword({
      oldPassword: passwordForm.oldPassword,
      newPassword: passwordForm.newPassword,
    });
    closePasswordModal();
    localStorage.removeItem('token');
    userStore.reset();
    message.success('密码修改成功，请使用新密码重新登录');
    router.push('/login');
  } catch (error) {
    message.error(getErrorMessage(error, '修改密码失败'));
  } finally {
    passwordSubmitting.value = false;
  }
};

const handleMenuClick = async ({ key }: { key: string }) => {
  if (key === 'logout') {
    try {
      await authApi.logout();
    } catch {
      // 登出接口失败不阻塞前端退出流程
    }
    localStorage.removeItem('token');
    userStore.reset();
    message.success('已安全退出登录');
    router.push('/login');
  } else if (key === 'changePassword') {
    passwordForm.oldPassword = '';
    passwordForm.newPassword = '';
    passwordForm.confirmPassword = '';
    passwordModalVisible.value = true;
  }
};

// 当前用户信息由路由守卫在导航前加载(见 router/index.ts),此处不再重复请求。
</script>

<style scoped>
.header {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  background: #fff;
  padding: 0 24px 0 0; /* 左侧留空供 logo 占位 */
  box-shadow: 0 1px 4px rgba(0, 21, 41, 0.08);
  z-index: 1;
}

.logo-area {
  display: flex;
  align-items: center;
  justify-content: center;
  height: 64px;
  background: #fff;
  overflow: hidden;
}

.logo {
  display: flex;
  align-items: center;
  gap: 0px;
  white-space: nowrap;
}

.logo-img {
  width: 24px;
  height: 24px;
  flex: none;
}

.logo-text {
  font-size: 22px;
  font-weight: bold;
  color: #2c3e50;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  letter-spacing: -0.2px;
  margin-left: 2px;
}

/* 骑缝悬浮圆形折叠按钮 (垂直定位移到第一个菜单项即监控面板文字的中心线上，默认呈现暗淡融入效果) */
.sider-trigger {
  position: absolute;
  top: 16px;
  right: -12px;
  width: 24px;
  height: 24px;
  background: #fff;
  border: 1px solid #e8e8e8;
  border-radius: 50%;
  display: flex;
  align-items: center;
  justify-content: center;
  cursor: pointer;
  box-shadow: 0 2px 6px rgba(0, 0, 0, 0.05);
  z-index: 101;
  opacity: 0.6; /* 默认状态半透明，稍微暗淡，减少视觉干扰 */
  transition: all 0.25s ease-in-out;
}

.sider-trigger :deep(svg) {
  fill: rgba(0, 0, 0, 0.35); /* 默认箭头使用偏暗淡的灰色 */
  transition: fill 0.25s ease-in-out;
}

.sider-trigger:hover {
  opacity: 1; /* 悬停时恢复完全亮起 */
  transform: scale(1.05);
  box-shadow: 0 2px 10px rgba(0, 0, 0, 0.1);
  border-color: #1890ff;
}

.sider-trigger:hover :deep(svg) {
  fill: #1890ff; /* 悬停时箭头变蓝 */
}

.right-actions {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: 16px;
}

.node-selector {
  display: flex;
  align-items: center;
}

.action-item {
  display: flex;
  align-items: center;
  color: rgba(0, 0, 0, 0.65);
  cursor: pointer;
  padding: 0 8px;
  height: 64px;
  transition: all 0.3s;
}

.action-item:hover {
  background: rgba(0, 0, 0, 0.025);
  color: #1890ff;
}

.user-info {
  display: flex;
  align-items: center;
  gap: 8px;
}

.username {
  font-size: 14px;
  color: rgba(0, 0, 0, 0.65);
}
</style>
