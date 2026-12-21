<template>
  <div class="plugin-page-container">
    <PageHeader title="插件配置" description="管理网关全局生效的认证、安全防护与流量治理策略插件">
      <template #extra>
        <a-button @click="sandboxVisible = true">表达式沙箱</a-button>
      </template>
    </PageHeader>
    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchPlugins"
    >
      <div class="plugin-filters">
        <a-radio-group
          v-model:value="filterState.category"
          class="segmented-radio"
          @change="applyFilter"
        >
          <a-radio-button value="all">全部</a-radio-button>
          <a-radio-button value="auth">认证授权</a-radio-button>
          <a-radio-button value="security">安全防护</a-radio-button>
          <a-radio-button value="traffic">流量控制</a-radio-button>
        </a-radio-group>
        <a-input
          v-model:value="filterState.keyword"
          class="plugin-search"
          placeholder="搜索插件名称或描述"
          allow-clear
          @change="scheduleApply"
          @pressEnter="applyFilter"
        >
          <template #prefix><SearchOutlined /></template>
        </a-input>
        <span class="enabled-toggle">
          <a-switch
            v-model:checked="filterState.enabledOnly"
            size="small"
            @change="applyFilter"
          />
          <span>仅看已启用</span>
        </span>
      </div>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchPlugins" />
    <template v-else>
      <ListSummaryBar
        :count="filteredPluginList.length"
        unit="个插件"
        :extra="`已启用 ${enabledCount} / 共 ${rawPluginList.length}`"
        :filters="activeFilters"
        @remove="handleRemoveFilter"
        @clear="handleReset"
      />
      <div class="plugin-list-scroll">
        <a-spin :spinning="loading" wrapper-class-name="plugin-spin">
          <div
            v-if="!loading && filteredPluginList.length === 0"
            class="plugin-empty-panel"
          >
            <TableEmptyState
              :title="emptyTitle"
              :description="emptyDescription"
              :action-text="activeFilters.length > 0 ? '重置筛选' : ''"
              @action="handleReset"
            />
          </div>
          <a-row v-else :gutter="[16, 16]">
            <a-col
              v-for="plugin in filteredPluginList"
              :key="plugin.name"
              :xs="24"
              :sm="12"
              :lg="8"
              :xl="6"
            >
              <a-card
                hoverable
                role="button"
                tabindex="0"
                class="plugin-card"
                :class="[`tone-${resolvePluginTone(plugin.category)}`, { 'is-enabled': plugin.enabled }]"
                :aria-label="`配置插件 ${formatPluginTitle(plugin.title, plugin.name)}`"
                @click="showConfigureDrawer(plugin)"
                @keydown.enter="showConfigureDrawer(plugin)"
                @keydown.space.prevent="showConfigureDrawer(plugin)"
              >
                <div class="card-header">
                  <div class="plugin-icon" aria-hidden="true">
                    <component :is="resolvePluginIcon(plugin.name)" />
                  </div>
                  <div class="plugin-title" :title="formatPluginTitle(plugin.title, plugin.name)">
                    {{ formatPluginTitle(plugin.title, plugin.name) }}
                  </div>
                  <StatusTag :tone="plugin.enabled ? 'success' : 'neutral'" :dot="plugin.enabled">
                    {{ plugin.enabled ? '已启用' : '未启用' }}
                  </StatusTag>
                </div>

                <div class="plugin-desc" :title="plugin.description">
                  {{ plugin.description }}
                </div>

                <div class="card-footer">
                  <span class="priority-label numeric-text">优先级 {{ plugin.priority ?? -100 }}</span>
                  <span class="config-cue">配置</span>
                </div>
              </a-card>
            </a-col>
          </a-row>
        </a-spin>
      </div>
    </template>

    <PluginConfigDrawer
      :open="drawerVisible"
      :plugin="selectedPlugin"
      :submitting="submitting"
      scope="global"
      @close="closeConfigDrawer"
      @submit="handleConfigSubmit"
    />

    <RuleExprSandboxDrawer :open="sandboxVisible" @close="sandboxVisible = false" />
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, ref } from 'vue';
import { SearchOutlined } from '@ant-design/icons-vue';
import { pluginApi } from '../../api/console';
import type { PluginConfigPayload, PluginViewItem } from '../../types/console';
import { readQueryBoolean, readQueryString } from '../../utils/queryParams';
import { formatPluginTitle } from '../../utils/pluginTitle';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import RuleExprSandboxDrawer from './components/RuleExprSandboxDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import { resolvePluginIcon, resolvePluginTone } from './pluginVisuals';

interface PluginListFilter {
  category: string;
  keyword: string;
  enabledOnly: boolean;
}

const PLUGIN_CATEGORY_LABELS: Record<string, string> = {
  all: '全部',
  auth: '认证授权',
  security: '安全防护',
  traffic: '流量控制',
};

function normalizeCategory(raw: string): string {
  return raw in PLUGIN_CATEGORY_LABELS ? raw : 'all';
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
} = useSyncedListFilter<PluginListFilter>({
  initial: { category: 'all', keyword: '', enabledOnly: false },
  codec: {
    decode: (query) => ({
      category: normalizeCategory(readQueryString(query, 'category')),
      keyword: readQueryString(query, 'keyword'),
      enabledOnly: readQueryBoolean(query, 'enabledOnly') ?? false,
    }),
    encode: (filter) => ({
      category: filter.category === 'all' ? undefined : filter.category,
      keyword: filter.keyword.trim() || undefined,
      enabledOnly: filter.enabledOnly ? 'true' : undefined,
    }),
    keys: ['category', 'keyword', 'enabledOnly'],
  },
});

const drawerVisible = ref(false);
const sandboxVisible = ref(false);
const selectedPlugin = ref<PluginViewItem | null>(null);

const {
  loading,
  loadError,
  items: rawPluginList,
  load: fetchPlugins,
} = useResourceList<PluginViewItem>({
  fetchList: () => pluginApi.listGlobal(),
  errorMessage: '加载插件列表失败',
});

const { submitting, runAction } = useMutationFeedback();

const filteredPluginList = computed(() => {
  const filter = appliedFilter.value;
  const keyword = filter.keyword.trim().toLowerCase();
  return rawPluginList.value.filter((plugin) => {
    if (filter.category !== 'all' && plugin.category !== filter.category) {
      return false;
    }
    if (filter.enabledOnly && !plugin.enabled) {
      return false;
    }
    if (keyword) {
      const haystack = `${plugin.name} ${plugin.title} ${plugin.description}`.toLowerCase();
      if (!haystack.includes(keyword)) {
        return false;
      }
    }
    return true;
  });
});

const enabledCount = computed(() => rawPluginList.value.filter((plugin) => plugin.enabled).length);

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.category !== 'all') {
    list.push({
      id: 'category',
      label: '分类',
      value: PLUGIN_CATEGORY_LABELS[filter.category] || filter.category,
    });
  }
  if (filter.keyword.trim()) {
    list.push({ id: 'keyword', label: '关键字', value: filter.keyword.trim() });
  }
  if (filter.enabledOnly) {
    list.push({ id: 'enabledOnly', label: '状态', value: '仅看已启用' });
  }
  return list;
});

const emptyTitle = computed(() =>
  rawPluginList.value.length === 0 ? '暂无插件' : '没有匹配的插件'
);

const emptyDescription = computed(() =>
  rawPluginList.value.length === 0
    ? '当前没有可配置的全局策略插件。'
    : '调整搜索关键字、分类或启用状态后重试。'
);

function handleRemoveFilter(id: string): void {
  if (id === 'category') {
    patchApplied({ category: 'all' });
  } else if (id === 'keyword') {
    patchApplied({ keyword: '' });
  } else if (id === 'enabledOnly') {
    patchApplied({ enabledOnly: false });
  }
}

const showConfigureDrawer = (plugin: PluginViewItem) => {
  selectedPlugin.value = plugin;
  drawerVisible.value = true;
};

const closeConfigDrawer = () => {
  drawerVisible.value = false;
  selectedPlugin.value = null;
};

async function handleConfigSubmit(payload: PluginConfigPayload): Promise<void> {
  const plugin = selectedPlugin.value;
  if (!plugin) return;
  await runAction({
    action: () => pluginApi.updateGlobal(plugin.name, payload),
    successMessage: payload.enabled ? '全局策略配置保存成功' : '插件已禁用，配置已从配置文件移除',
    errorMessage: '保存全局策略配置失败',
    onSuccess: async () => {
      closeConfigDrawer();
      await fetchPlugins();
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void fetchPlugins();
});
</script>

<style scoped>
.plugin-page-container {
  display: flex;
  flex-direction: column;
  height: 100%;
  overflow: hidden;
}

.plugin-filters {
  display: flex;
  align-items: center;
  gap: var(--space-2) var(--space-3);
  flex-wrap: wrap;
  width: 100%;
}

.plugin-search {
  width: 240px;
  max-width: 100%;
}

.enabled-toggle {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: var(--font-size-sm);
  color: var(--color-text-secondary);
  white-space: nowrap;
}

.plugin-list-scroll {
  flex: 1;
  padding: var(--space-1) var(--space-2) var(--space-3) 2px;
  margin: 0 calc(var(--space-2) * -1) 0 -2px;
  overflow-x: hidden;
  overflow-y: auto;
}

.plugin-empty-panel {
  padding: var(--space-6) var(--space-4);
  background: var(--color-bg-container);
  border: 1px dashed var(--color-border-strong);
  border-radius: var(--radius-lg);
}

@media (max-width: 768px) {
  .plugin-search {
    width: 100%;
  }
}

:deep(.plugin-spin) {
  min-height: 100%;
}

:deep(.plugin-spin .ant-spin-container) {
  min-height: 100%;
}

.plugin-card {
  position: relative;
  display: flex;
  flex-direction: column;
  height: 100%;
  cursor: pointer;
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
  transition: border-color var(--transition-base), box-shadow var(--transition-base),
    transform var(--transition-fast);
}

.plugin-card.is-enabled {
  border-color: var(--color-success-border);
  box-shadow: inset 0 2px 0 var(--color-success), var(--shadow-card);
}

.plugin-card:hover {
  border-color: var(--color-primary-border);
  box-shadow: var(--shadow-card-hover);
  transform: translateY(-1px);
}

.plugin-card:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.plugin-card:hover .config-cue {
  color: var(--color-primary);
}

.plugin-card :deep(.ant-card-body) {
  display: flex;
  flex-direction: column;
  flex: 1;
  height: 100%;
  padding: var(--space-4) var(--space-5) var(--space-3);
}

.card-header {
  display: flex;
  align-items: center;
  gap: 10px;
  margin-bottom: var(--space-3);
}

.plugin-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  width: 36px;
  height: 36px;
  font-size: 18px;
  border-radius: var(--radius-lg);
}

.card-header :deep(.status-tag) {
  flex: none;
}

.tone-auth .plugin-icon {
  color: var(--color-primary);
  background: var(--color-primary-soft);
}

.tone-security .plugin-icon {
  color: var(--color-danger-accent);
  background: var(--color-danger-soft);
}

.tone-traffic .plugin-icon {
  color: var(--color-info);
  background: var(--color-info-soft);
}

.tone-default .plugin-icon {
  color: var(--color-text-secondary);
  background: var(--color-bg-muted);
}

.plugin-title {
  display: -webkit-box;
  flex: 1;
  min-width: 0;
  overflow: hidden;
  font-size: var(--font-size-lg);
  font-weight: 600;
  line-height: 24px;
  color: var(--color-text-heading);
  overflow-wrap: anywhere;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}

.plugin-desc {
  display: -webkit-box;
  min-height: 40px;
  margin-bottom: var(--space-3);
  overflow: hidden;
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
  overflow-wrap: anywhere;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}

.card-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding-top: var(--space-3);
  margin-top: auto;
  border-top: 1px solid var(--color-border);
}

.priority-label {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.config-cue {
  font-size: var(--font-size-xs);
  font-weight: 500;
  color: var(--color-text-tertiary);
  transition: color var(--transition-fast);
}
</style>
