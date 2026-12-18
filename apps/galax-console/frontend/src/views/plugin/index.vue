<template>
  <div class="plugin-page-container">
    <PageHeader title="插件配置" description="配置网关全局策略插件的启用状态、执行顺序与参数">
    </PageHeader>
    <FilterBar
      :show-search="false"
      :show-reset="false"
      :refresh-loading="loading"
      @refresh="fetchPlugins"
    >
      <a-radio-group v-model:value="activeCategory" button-style="solid">
        <a-radio-button value="all">全部</a-radio-button>
        <a-radio-button value="auth">认证授权</a-radio-button>
        <a-radio-button value="security">安全防护</a-radio-button>
        <a-radio-button value="traffic">流量控制</a-radio-button>
      </a-radio-group>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchPlugins" />
    <div v-else class="plugin-list-scroll">
      <a-spin :spinning="loading" wrapper-class-name="plugin-spin">
        <a-empty
          v-if="!loading && filteredPluginList.length === 0"
          description="当前分类下暂无插件"
        />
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
              class="plugin-card"
              :class="`tone-${resolvePluginTone(plugin.category)}`"
            >
              <div class="card-header">
                <div class="plugin-icon" aria-hidden="true">
                  <component :is="resolvePluginIcon(plugin.name)" />
                </div>
                <StatusTag :tone="plugin.enabled ? 'success' : 'neutral'">
                  {{ plugin.enabled ? '已启用' : '未启用' }}
                </StatusTag>
              </div>

              <div class="plugin-title" :title="plugin.title || plugin.name">
                {{ plugin.title || plugin.name }}
              </div>
              <div class="plugin-desc" :title="plugin.description">
                {{ plugin.description }}
              </div>

              <div class="card-footer">
                <span class="priority-label">优先级: {{ plugin.priority ?? -100 }}</span>
                <a-button
                  type="link"
                  size="small"
                  class="config-link"
                  @click="showConfigureDrawer(plugin)"
                >
                  配置
                </a-button>
              </div>
            </a-card>
          </a-col>
        </a-row>
      </a-spin>
    </div>

    <PluginConfigDrawer
      :open="drawerVisible"
      :plugin="selectedPlugin"
      :submitting="submitting"
      scope="global"
      @close="closeConfigDrawer"
      @submit="handleConfigSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, ref } from 'vue';
import { pluginApi } from '../../api/console';
import type { PluginConfigPayload, PluginViewItem } from '../../types/console';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import { resolvePluginIcon, resolvePluginTone } from './pluginVisuals';

const activeCategory = ref('all');
const drawerVisible = ref(false);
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
  if (activeCategory.value === 'all') {
    return rawPluginList.value;
  }
  return rawPluginList.value.filter((plugin) => plugin.category === activeCategory.value);
});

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

.plugin-list-scroll {
  flex: 1;
  padding: var(--space-1) var(--space-2) var(--space-3) 2px;
  margin: 0 calc(var(--space-2) * -1) 0 -2px;
  overflow-x: hidden;
  overflow-y: auto;
}

:deep(.plugin-spin) {
  min-height: 100%;
}

:deep(.plugin-spin .ant-spin-container) {
  min-height: 100%;
}

.plugin-card {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 236px;
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
  transition: border-color var(--transition-base), box-shadow var(--transition-base);
}

.plugin-card:hover {
  border-color: var(--color-primary-border);
  box-shadow: var(--shadow-card-hover);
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
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--space-3);
  margin-bottom: var(--space-3);
}

.plugin-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  width: 42px;
  height: 42px;
  font-size: 20px;
  border-radius: var(--radius-xl);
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
  min-height: 44px;
  margin-bottom: 6px;
  overflow: hidden;
  font-size: 15px;
  font-weight: 600;
  line-height: 22px;
  color: var(--color-text-heading);
  overflow-wrap: anywhere;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}

.plugin-desc {
  display: -webkit-box;
  min-height: 60px;
  margin-bottom: var(--space-3);
  overflow: hidden;
  font-size: var(--font-size-sm);
  line-height: 20px;
  color: var(--color-text-tertiary);
  overflow-wrap: anywhere;
  -webkit-line-clamp: 3;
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

.config-link {
  height: auto;
  padding: 0;
  font-weight: 500;
}
</style>
