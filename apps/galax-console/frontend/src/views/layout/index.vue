<template>
  <a-layout class="app-shell">
    <AppHeader
      :collapsed="collapsed"
      :mobile="isMobile"
      @toggle-mobile-nav="mobileNavOpen = true"
      @change-password="passwordModalVisible = true"
      @logout="handleLogout"
    />

    <a-layout class="app-body">
      <AppSidebar
        v-if="!isMobile"
        :collapsed="collapsed"
        @toggle-collapse="toggleCollapse"
      />

      <a-layout class="app-main">
        <a-layout-content class="app-content">
          <ConfigApplyFailureBanner />
          <router-view v-slot="{ Component }">
            <component :is="Component" :key="routeViewKey" class="page-view" />
          </router-view>
        </a-layout-content>
      </a-layout>
    </a-layout>

    <a-drawer
      v-model:open="mobileNavOpen"
      placement="left"
      :width="240"
      :closable="false"
      :body-style="mobileDrawerBodyStyle"
    >
      <AppSidebar
        :collapsed="false"
        :show-trigger="false"
        @navigate="mobileNavOpen = false"
      />
    </a-drawer>

    <ChangePasswordModal v-model:open="passwordModalVisible" />
  </a-layout>
</template>

<script lang="ts" setup>
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { useConfigStatusStore } from '../../stores/configStatus';
import { useNodeStore } from '../../stores/node';
import { useUserStore } from '../../stores/user';
import { authApi } from '../../api/console';
import { useVisibilityInterval } from '../../composables/useVisibilityInterval';
import AppHeader from './AppHeader.vue';
import AppSidebar from './AppSidebar.vue';
import ChangePasswordModal from './ChangePasswordModal.vue';
import ConfigApplyFailureBanner from './ConfigApplyFailureBanner.vue';

const route = useRoute();
const router = useRouter();
const userStore = useUserStore();
const nodeStore = useNodeStore();
const configStatusStore = useConfigStatusStore();

const SIDEBAR_COLLAPSED_STORAGE_KEY = 'galax-console-sidebar-collapsed';
const NARROW_VIEWPORT_QUERY = '(max-width: 1024px)';
const MOBILE_VIEWPORT_QUERY = '(max-width: 768px)';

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

function isMobileViewport(): boolean {
  return typeof window !== 'undefined' && window.matchMedia(MOBILE_VIEWPORT_QUERY).matches;
}

const storedCollapsed = ref(readStoredCollapsed());
const collapsed = ref(storedCollapsed.value || isNarrowViewport());
const isMobile = ref(isMobileViewport());
const mobileNavOpen = ref(false);
const mobileDrawerBodyStyle = { padding: '0', height: '100%' };
let viewportQuery: MediaQueryList | null = null;
let mobileQuery: MediaQueryList | null = null;

// 仅按路由路径作为视图 key：query 变化不重建页面，运行态节点切换由各页面 composable 局部刷新，
// 从而保留筛选条件与滚动位置。
const routeViewKey = computed(() => route.path);

function handleViewportChange(event: MediaQueryListEvent): void {
  collapsed.value = event.matches ? true : storedCollapsed.value;
}

function handleMobileViewportChange(event: MediaQueryListEvent): void {
  isMobile.value = event.matches;
  if (!event.matches) {
    mobileNavOpen.value = false;
  }
}

watch(
  () => nodeStore.selectedNodeId,
  () => {
    void configStatusStore.refresh();
  }
);

watch(
  () => route.path,
  () => {
    mobileNavOpen.value = false;
  }
);

useVisibilityInterval(() => nodeStore.fetchNodes(), 30000);
useVisibilityInterval(() => configStatusStore.refresh(), 10000);

onMounted(() => {
  void nodeStore.fetchNodes();
  void configStatusStore.refresh();
  viewportQuery = window.matchMedia(NARROW_VIEWPORT_QUERY);
  viewportQuery.addEventListener('change', handleViewportChange);
  mobileQuery = window.matchMedia(MOBILE_VIEWPORT_QUERY);
  isMobile.value = mobileQuery.matches;
  mobileQuery.addEventListener('change', handleMobileViewportChange);
});

onUnmounted(() => {
  viewportQuery?.removeEventListener('change', handleViewportChange);
  viewportQuery = null;
  mobileQuery?.removeEventListener('change', handleMobileViewportChange);
  mobileQuery = null;
});

const toggleCollapse = () => {
  collapsed.value = !collapsed.value;
  storedCollapsed.value = collapsed.value;
  persistStoredCollapsed(collapsed.value);
};

const passwordModalVisible = ref(false);

const handleLogout = async () => {
  try {
    await authApi.logout();
  } catch {
    // 登出接口失败不阻塞前端退出流程
  }
  localStorage.removeItem('token');
  userStore.reset();
  message.success('已安全退出登录');
  router.push('/login');
};
</script>

<style scoped>
.app-shell {
  height: 100vh;
  overflow: hidden;
}

.app-body {
  height: calc(100vh - var(--header-height));
  overflow: hidden;
}

.app-main {
  height: 100%;
  overflow: hidden;
}

/* 内容区直接贴合 Header 与 Sider，仅保留一层内边距，避免画布留白与卡片内边距叠加 */
.app-content {
  height: 100%;
  margin: 0;
  padding: var(--page-padding);
  overflow-y: auto;
  background: var(--color-bg-page);
}

@media (max-width: 768px) {
  .app-content {
    padding: var(--space-4);
  }
}
</style>
