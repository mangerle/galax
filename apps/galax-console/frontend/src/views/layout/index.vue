<template>
  <a-layout class="app-shell">
    <!-- 顶部 Header 导航栏 -->
    <a-layout-header class="header">
      <!-- 左侧 Logo 区 (固定宽度 200px 永不折叠，显示 Galax 文本，与侧边栏对齐) -->
      <div class="logo-area" :class="{ collapsed }">
        <BrandLogo :compact="collapsed" />
      </div>
      
      <div class="right-actions">
        <ConfigApplyStatusIndicator />
        <NodeSelector />

        <!-- 顶部右侧 Github 图标 -->
        <a
          href="https://github.com/mangerle/galax"
          target="_blank"
          rel="noopener noreferrer"
          class="action-item header-github"
          aria-label="打开 Galax GitHub 仓库"
        >
          <GithubOutlined style="font-size: 18px" />
        </a>
        
        <!-- 用户信息下拉头像 -->
        <a-dropdown
          :trigger="['click']"
          overlay-class-name="user-action-menu"
          :overlay-style="{ minWidth: '152px' }"
        >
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
              <a-menu-divider />
              <a-menu-item key="logout">
                <template #icon><LogoutOutlined /></template>
                安全退出
              </a-menu-item>
            </a-menu>
          </template>
        </a-dropdown>
      </div>
    </a-layout-header>

    <a-layout class="app-body">
      <!-- 左侧 Sider 侧边栏 (只折叠菜单栏，宽度在 200px 和 56px 之间变化) -->
      <a-layout-sider
        v-model:collapsed="collapsed"
        :trigger="null"
        collapsible
        width="200"
        collapsedWidth="56"
        class="app-sider"
      >
        <!-- 悬浮圆形折叠按钮 (垂直定位下移到第一个菜单项即监控面板的中心点，高还原骑缝吸附) -->
        <button
          type="button"
          class="sider-trigger"
          :aria-label="collapsed ? '展开侧边栏' : '收起侧边栏'"
          :aria-expanded="!collapsed"
          @click="toggleCollapse"
        >
          <RightOutlined v-if="collapsed" />
          <LeftOutlined v-else />
        </button>

        <a-menu
          v-model:selectedKeys="selectedKeys"
          mode="inline"
          class="app-menu"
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
      <a-layout class="app-main">
        <a-layout-content class="app-content">
          <ConfigApplyFailureBanner />
          <router-view :key="routeViewKey" />
        </a-layout-content>
      </a-layout>
    </a-layout>

    <ChangePasswordModal v-model:open="passwordModalVisible" />
  </a-layout>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { useConfigStatusStore } from '../../stores/configStatus';
import { useNodeStore } from '../../stores/node';
import { useUserStore } from '../../stores/user';
import { message } from 'ant-design-vue';
import { authApi } from '../../api/console';
import BrandLogo from '../../components/BrandLogo.vue';
import ChangePasswordModal from './ChangePasswordModal.vue';
import ConfigApplyFailureBanner from './ConfigApplyFailureBanner.vue';
import ConfigApplyStatusIndicator from './ConfigApplyStatusIndicator.vue';
import NodeSelector from './NodeSelector.vue';
import {
  GithubOutlined,
  LockOutlined,
  LogoutOutlined,
  DashboardOutlined,
  UnorderedListOutlined,
  DeploymentUnitOutlined,
  FolderOutlined,
  GlobalOutlined,
  SafetyCertificateOutlined,
  AppstoreOutlined,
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
  FolderOutlined,
  GlobalOutlined,
  SafetyCertificateOutlined,
  AppstoreOutlined,
  SettingOutlined,
  ApiOutlined,
  CloudServerOutlined,
  TeamOutlined
};

const route = useRoute();
const router = useRouter();
const userStore = useUserStore();
const nodeStore = useNodeStore();
const configStatusStore = useConfigStatusStore();

const SIDEBAR_COLLAPSED_STORAGE_KEY = 'galax-console-sidebar-collapsed';
const NARROW_VIEWPORT_QUERY = '(max-width: 1024px)';

function readStoredCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_COLLAPSED_STORAGE_KEY) === '1';
  } catch {
    return false;
  }
}

function persistStoredCollapsed(collapsedValue: boolean): void {
  try {
    localStorage.setItem(SIDEBAR_COLLAPSED_STORAGE_KEY, collapsedValue ? '1' : '0');
  } catch {
    // 隐私模式或存储不可用时仅保留内存状态
  }
}

function isNarrowViewport(): boolean {
  return typeof window !== 'undefined' && window.innerWidth <= 1024;
}

const storedCollapsed = ref(readStoredCollapsed());
const collapsed = ref(storedCollapsed.value || isNarrowViewport());
let viewportQuery: MediaQueryList | null = null;
let nodeRefreshTimer: ReturnType<typeof setInterval> | null = null;
let configStatusTimer: ReturnType<typeof setInterval> | null = null;

const CONFIG_STATUS_POLL_INTERVAL_MS = 10000;

const routeViewKey = computed(
  () => `${route.fullPath}::${nodeStore.selectedNodeId}`
);

function stopConfigStatusPolling() {
  if (configStatusTimer !== null) {
    clearInterval(configStatusTimer);
    configStatusTimer = null;
  }
}

function startConfigStatusPolling() {
  stopConfigStatusPolling();
  if (document.hidden) return;
  configStatusTimer = setInterval(() => {
    void configStatusStore.refresh();
  }, CONFIG_STATUS_POLL_INTERVAL_MS);
}

function handleVisibilityChange() {
  if (document.hidden) {
    stopConfigStatusPolling();
    return;
  }
  void configStatusStore.refresh();
  startConfigStatusPolling();
}

function handleViewportChange(event: MediaQueryListEvent) {
  collapsed.value = event.matches ? true : storedCollapsed.value;
}

watch(
  () => nodeStore.selectedNodeId,
  () => {
    void configStatusStore.refresh();
  }
);

onMounted(() => {
  void nodeStore.fetchNodes();
  void configStatusStore.refresh();
  nodeRefreshTimer = setInterval(() => {
    void nodeStore.fetchNodes();
  }, 30000);
  startConfigStatusPolling();
  document.addEventListener('visibilitychange', handleVisibilityChange);
  viewportQuery = window.matchMedia(NARROW_VIEWPORT_QUERY);
  viewportQuery.addEventListener('change', handleViewportChange);
});

onUnmounted(() => {
  document.removeEventListener('visibilitychange', handleVisibilityChange);
  viewportQuery?.removeEventListener('change', handleViewportChange);
  viewportQuery = null;
  if (nodeRefreshTimer !== null) {
    clearInterval(nodeRefreshTimer);
    nodeRefreshTimer = null;
  }
  stopConfigStatusPolling();
});

const toggleCollapse = () => {
  collapsed.value = !collapsed.value;
  storedCollapsed.value = collapsed.value;
  persistStoredCollapsed(collapsed.value);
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
    passwordModalVisible.value = true;
  }
};

// 当前用户信息由路由守卫在导航前加载(见 router/index.ts),此处不再重复请求。
</script>

<style scoped>

.app-shell {
  height: 100vh;
  overflow: hidden;
}

.app-body {
  height: calc(100vh - 64px);
  overflow: hidden;
}

.app-sider {
  background: var(--color-bg-container);
  position: relative;
  height: 100%;
}

.app-menu {
  height: 100%;
  border-right: 0;
  padding-top: 8px;
  overflow-y: auto;
  overflow-x: hidden;
}

.app-main {
  padding: var(--page-padding);
  height: 100%;
  overflow: hidden;
}

.app-content {
  background: var(--color-bg-container);
  padding: var(--page-padding);
  margin: 0;
  height: 100%;
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-card);
  overflow-y: auto;
}
.header {
  display: flex;
  justify-content: flex-end;
  align-items: center;
  background: var(--color-bg-container);
  padding: 0 24px 0 0; /* 左侧留空供 logo 占位 */
  box-shadow: 0 1px 4px rgba(0, 21, 41, 0.08);
  z-index: 1;
}

.logo-area {
  display: flex;
  align-items: center;
  justify-content: flex-start;
  width: 200px;
  height: 64px;
  padding: 0 24px;
  box-sizing: border-box;
  background: var(--color-bg-container);
  overflow: hidden;
  transition: width 0.2s ease, padding 0.2s ease;
}

.logo-area.collapsed {
  width: 56px;
  padding: 0;
  justify-content: center;
}

/* 骑缝悬浮圆形折叠按钮 (垂直定位移到第一个菜单项即监控面板文字的中心线上，默认呈现暗淡融入效果) */
.sider-trigger {
  position: absolute;
  top: 16px;
  right: -12px;
  width: 24px;
  height: 24px;
  padding: 0;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border-strong);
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

.sider-trigger:focus-visible {
  opacity: 1;
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.sider-trigger :deep(svg) {
  fill: rgba(0, 0, 0, 0.35); /* 默认箭头使用偏暗淡的灰色 */
  transition: fill 0.25s ease-in-out;
}

.sider-trigger:hover {
  opacity: 1; /* 悬停时恢复完全亮起 */
  transform: scale(1.05);
  box-shadow: 0 2px 10px rgba(0, 0, 0, 0.1);
  border-color: var(--color-primary);
}

.sider-trigger:hover :deep(svg) {
  fill: var(--color-primary); /* 悬停时箭头变蓝 */
}

.right-actions {
  margin-left: auto;
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 16px;
  min-width: 0;
  flex: 1;
}

.action-item {
  display: flex;
  align-items: center;
  color: var(--color-text);
  cursor: pointer;
  padding: 0 8px;
  height: 64px;
  transition: all 0.3s;
}

.action-item:hover {
  background: rgba(0, 0, 0, 0.025);
  color: var(--color-primary);
}

.user-info {
  display: flex;
  align-items: center;
  gap: 8px;
}

.username {
  font-size: 14px;
  color: var(--color-text);
  max-width: 120px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

@media (max-width: 1180px) {
  .username {
    display: none;
  }

  .right-actions {
    gap: 8px;
  }
}

@media (max-width: 900px) {
  .header {
    padding-right: 12px;
  }

  .header-github {
    display: none;
  }

  .right-actions {
    gap: 6px;
  }

  .action-item {
    padding: 0 4px;
  }
}

:global(.user-action-menu .ant-dropdown-menu) {
  min-width: 152px;
  padding: 6px;
}

:global(.user-action-menu .ant-dropdown-menu-item) {
  padding: 7px 12px;
  white-space: nowrap;
}

:global(.user-action-menu .ant-dropdown-menu-item .ant-dropdown-menu-title-content) {
  white-space: nowrap;
}
</style>
