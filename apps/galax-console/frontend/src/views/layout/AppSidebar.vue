<template>
  <a-layout-sider
    :collapsed="collapsed"
    :trigger="null"
    collapsible
    :width="showTrigger ? siderWidth : 240"
    :collapsed-width="collapsedWidth"
    class="app-sider"
    :class="{ 'in-drawer': !showTrigger }"
  >
    <button
      v-if="showTrigger"
      type="button"
      class="sider-trigger"
      :aria-label="collapsed ? '展开侧边栏' : '收起侧边栏'"
      :aria-expanded="!collapsed"
      @click="emit('toggle-collapse')"
    >
      <RightOutlined v-if="collapsed" />
      <LeftOutlined v-else />
    </button>

    <a-menu
      :selected-keys="selectedKeys"
      :open-keys="openKeys"
      mode="inline"
      class="app-menu"
      @click="handleMenuSelect"
      @update:open-keys="handleOpenKeysChange"
    >
      <template v-for="group in visibleGroups" :key="group.key">
        <a-menu-item v-if="group.items.length === 1" :key="group.items[0].path">
          <template #icon>
            <component :is="group.items[0].icon" />
          </template>
          <span>{{ group.items[0].title }}</span>
        </a-menu-item>
        <a-sub-menu v-else :key="group.key">
          <template #icon>
            <component :is="group.icon" />
          </template>
          <template #title>{{ group.title }}</template>
          <a-menu-item v-for="item in group.items" :key="item.path">
            <template #icon>
              <component :is="item.icon" />
            </template>
            <span>{{ item.title }}</span>
          </a-menu-item>
        </a-sub-menu>
      </template>
    </a-menu>
  </a-layout-sider>
</template>

<script lang="ts" setup>
import { computed, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { LeftOutlined, RightOutlined } from '@ant-design/icons-vue';
import { useUserStore } from '../../stores/user';
import { NAV_GROUPS } from '../../router/navigation';

withDefaults(
  defineProps<{
    collapsed: boolean;
    showTrigger?: boolean;
  }>(),
  { showTrigger: true }
);

const emit = defineEmits<{
  (e: 'toggle-collapse'): void;
  (e: 'navigate'): void;
}>();

const route = useRoute();
const router = useRouter();
const userStore = useUserStore();

const siderWidth = 200;
const collapsedWidth = 56;
const OPEN_KEYS_STORAGE_KEY = 'galax-console-menu-open-keys';

function readStoredOpenKeys(): string[] | null {
  try {
    const raw = localStorage.getItem(OPEN_KEYS_STORAGE_KEY);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return null;
    return parsed.filter((item): item is string => typeof item === 'string');
  } catch {
    return null;
  }
}

function persistOpenKeys(keys: string[]): void {
  try {
    localStorage.setItem(OPEN_KEYS_STORAGE_KEY, JSON.stringify(keys));
  } catch {
    // 存储不可用时仅保留内存状态
  }
}

const visibleGroups = computed(() =>
  NAV_GROUPS.map((group) => ({
    ...group,
    items: group.items.filter((item) => !item.requireAdmin || userStore.isAdmin()),
  })).filter((group) => group.items.length > 0)
);

const multiGroupKeys = computed(() =>
  visibleGroups.value.filter((group) => group.items.length > 1).map((group) => group.key)
);

const initialStoredKeys = readStoredOpenKeys();
const openKeys = ref<string[]>(
  initialStoredKeys === null
    ? [...multiGroupKeys.value]
    : initialStoredKeys.filter((key) => multiGroupKeys.value.includes(key))
);

// 角色变化导致分组显隐变化时，保持有效分组的展开状态
watch(
  () => visibleGroups.value.map((group) => group.key).join(','),
  () => {
    const stored = readStoredOpenKeys();
    openKeys.value =
      stored === null
        ? [...multiGroupKeys.value]
        : stored.filter((key) => multiGroupKeys.value.includes(key));
  }
);

const activeMenuPath = computed(() => {
  const activeMenu = route.meta?.activeMenu;
  return typeof activeMenu === 'string' ? activeMenu : route.path;
});

// 当前路由所属多条目分组若被折叠则自动展开，确保刷新或直接访问详情页时菜单高亮可见
watch(
  activeMenuPath,
  (path) => {
    const group = visibleGroups.value.find(
      (item) => item.items.length > 1 && item.items.some((nav) => nav.path === path)
    );
    if (group && !openKeys.value.includes(group.key)) {
      openKeys.value = [...openKeys.value, group.key];
      persistOpenKeys(openKeys.value);
    }
  },
  { immediate: true }
);

const selectedKeys = computed(() => [activeMenuPath.value]);

const handleOpenKeysChange = (keys: (string | number)[]) => {
  openKeys.value = keys
    .map((key) => String(key))
    .filter((key) => multiGroupKeys.value.includes(key));
  persistOpenKeys(openKeys.value);
};

const handleMenuSelect = ({ key }: { key: string | number }) => {
  void router.push(String(key));
  emit('navigate');
};
</script>

<style scoped>
.app-sider {
  position: relative;
  height: 100%;
  background: var(--color-bg-container);
  border-right: 1px solid var(--color-border);
}

.app-sider.in-drawer {
  border-right: none;
}

.app-menu {
  height: 100%;
  padding-top: var(--space-2);
  overflow-x: hidden;
  overflow-y: auto;
  border-right: 0;
  background: transparent;
}

.sider-trigger {
  position: absolute;
  top: 12px;
  right: -12px;
  z-index: 101;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  padding: 0;
  color: var(--color-text-tertiary);
  cursor: pointer;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border-strong);
  border-radius: 50%;
  box-shadow: var(--shadow-sm);
  opacity: 0.65;
  transition: opacity var(--transition-base), color var(--transition-base),
    border-color var(--transition-base), box-shadow var(--transition-base);
}

.sider-trigger:hover {
  color: var(--color-primary);
  border-color: var(--color-primary);
  box-shadow: var(--shadow-card-hover);
  opacity: 1;
}

.sider-trigger:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
  opacity: 1;
}
</style>
