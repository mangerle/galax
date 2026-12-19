<template>
  <a-layout-header class="header">
    <div class="logo-area" :class="{ collapsed: !mobile && collapsed, 'is-mobile': mobile }">
      <button
        v-if="mobile"
        type="button"
        class="header-icon-button mobile-menu-button"
        aria-label="打开导航菜单"
        @click="emit('toggle-mobile-nav')"
      >
        <MenuOutlined />
      </button>
      <BrandLogo :compact="mobile || collapsed" />
    </div>

    <nav v-if="!mobile && breadcrumb.title" class="header-breadcrumb" aria-label="当前页面位置">
      <span v-if="breadcrumb.group" class="breadcrumb-group">{{ breadcrumb.group }}</span>
      <span v-if="breadcrumb.group" class="breadcrumb-sep" aria-hidden="true">/</span>
      <span class="breadcrumb-current">{{ breadcrumb.title }}</span>
    </nav>

    <div class="right-actions">
      <ConfigApplyStatusIndicator />
      <NodeSelector v-if="!mobile" />

      <a-tooltip :title="themeTooltip">
        <button
          type="button"
          class="header-icon-button"
          :aria-label="themeTooltip"
          @click="themeStore.toggle()"
        >
          <BulbFilled v-if="themeStore.isDark" />
          <BulbOutlined v-else />
        </button>
      </a-tooltip>

      <a
        href="https://github.com/mangerle/galax"
        target="_blank"
        rel="noopener noreferrer"
        class="header-icon-button header-github"
        aria-label="打开 Galax GitHub 仓库"
      >
        <GithubOutlined />
      </a>

      <a-dropdown
        :trigger="['click']"
        overlay-class-name="user-action-menu"
        :overlay-style="{ minWidth: '152px' }"
      >
        <button type="button" class="user-trigger" aria-label="打开用户菜单">
          <a-avatar
            size="small"
            :src="userStore.currentUser.avatarUrl || undefined"
          >{{ userStore.currentUser.displayName.charAt(0) }}</a-avatar>
          <span class="username">{{ userStore.currentUser.displayName }}</span>
        </button>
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
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import { useRoute } from 'vue-router';
import {
  BulbFilled,
  BulbOutlined,
  GithubOutlined,
  LockOutlined,
  LogoutOutlined,
  MenuOutlined,
} from '@ant-design/icons-vue';
import { NAV_GROUPS } from '../../router/navigation';
import { useUserStore } from '../../stores/user';
import { useThemeStore } from '../../stores/theme';
import BrandLogo from '../../components/BrandLogo.vue';
import ConfigApplyStatusIndicator from './ConfigApplyStatusIndicator.vue';
import NodeSelector from './NodeSelector.vue';

defineProps<{
  collapsed: boolean;
  mobile?: boolean;
}>();

const emit = defineEmits<{
  (e: 'change-password'): void;
  (e: 'logout'): void;
  (e: 'toggle-mobile-nav'): void;
}>();

const route = useRoute();
const userStore = useUserStore();
const themeStore = useThemeStore();

const breadcrumb = computed(() => {
  const title = typeof route.meta?.title === 'string' ? route.meta.title : '';
  const groupKey = typeof route.meta?.group === 'string' ? route.meta.group : '';
  const group = NAV_GROUPS.find((item) => item.key === groupKey)?.title ?? '';
  return { group, title };
});

const themeTooltip = computed(() =>
  themeStore.isDark ? '切换为浅色主题' : '切换为深色主题'
);

const handleMenuClick = ({ key }: { key: string }) => {
  if (key === 'logout') {
    emit('logout');
  } else if (key === 'changePassword') {
    emit('change-password');
  }
};
</script>

<style scoped>
.header {
  display: flex;
  align-items: center;
  height: var(--header-height);
  padding: 0 var(--space-5) 0 0;
  background: var(--color-bg-container);
  border-bottom: 1px solid var(--color-border);
  box-shadow: var(--shadow-header);
  z-index: 1;
}

.logo-area {
  display: flex;
  align-items: center;
  justify-content: flex-start;
  flex: none;
  width: var(--sider-width);
  height: var(--header-height);
  padding: 0 var(--space-5);
  overflow: hidden;
  background: var(--color-bg-container);
  border-right: 1px solid var(--color-border);
  transition: width var(--transition-base), padding var(--transition-base);
}

.logo-area.collapsed {
  width: var(--sider-collapsed-width);
  padding: 0;
  justify-content: center;
}

.logo-area.is-mobile {
  width: auto;
  padding: 0 var(--space-3);
  gap: var(--space-2);
  border-right: none;
}

.mobile-menu-button {
  flex: none;
}

.header-breadcrumb {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
  min-width: 0;
  padding-left: var(--space-5);
  font-size: var(--font-size-sm);
  white-space: nowrap;
}

.breadcrumb-group {
  color: var(--color-text-tertiary);
}

.breadcrumb-sep {
  color: var(--color-border-strong);
  font-size: var(--font-size-xs);
}

.breadcrumb-current {
  overflow: hidden;
  font-weight: 500;
  color: var(--color-text-heading);
  text-overflow: ellipsis;
}

.right-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: var(--space-3);
  flex: 1;
  min-width: 0;
  margin-left: auto;
}

.header-icon-button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 32px;
  height: 32px;
  padding: 0;
  font-size: 17px;
  color: var(--color-text-secondary);
  background: transparent;
  border: none;
  border-radius: var(--radius-md);
  cursor: pointer;
  transition: background-color var(--transition-fast), color var(--transition-fast);
}

.header-icon-button:hover {
  color: var(--color-primary);
  background: var(--color-bg-hover);
}

.header-icon-button:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.user-trigger {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
  height: 36px;
  padding: 0 var(--space-2);
  font: inherit;
  color: var(--color-text);
  background: transparent;
  border: none;
  border-radius: var(--radius-md);
  cursor: pointer;
  transition: background-color var(--transition-fast);
}

.user-trigger:hover {
  background: var(--color-bg-hover);
}

.user-trigger:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.username {
  max-width: 120px;
  overflow: hidden;
  font-size: var(--font-size-base);
  color: var(--color-text);
  text-overflow: ellipsis;
  white-space: nowrap;
}

@media (max-width: 1180px) {
  .username {
    display: none;
  }

  .right-actions {
    gap: var(--space-2);
  }
}

@media (max-width: 900px) {
  .header {
    padding-right: var(--space-3);
  }

  .header-breadcrumb,
  .header-github {
    display: none;
  }

  .right-actions {
    gap: var(--space-1);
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
