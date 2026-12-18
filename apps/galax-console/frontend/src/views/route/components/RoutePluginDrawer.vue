<template>
  <AppDrawer
    :title="`路由插件配置：${routeName}`"
    size="md"
    :open="open"
    @close="emit('close')"
  >
    <a-spin :spinning="loading">
      <a-radio-group
        v-model:value="activeCategory"
        button-style="solid"
        class="category-switch"
      >
        <a-radio-button value="all">全部</a-radio-button>
        <a-radio-button value="auth">认证授权</a-radio-button>
        <a-radio-button value="security">安全防护</a-radio-button>
        <a-radio-button value="traffic">流量控制</a-radio-button>
      </a-radio-group>

      <a-row :gutter="[16, 16]">
        <a-col v-for="plugin in filteredPlugins" :key="plugin.name" :xs="24" :sm="12">
          <a-card hoverable size="small" class="plugin-card">
            <a-card-meta :title="plugin.title">
              <template #description>
                <div class="plugin-desc">{{ plugin.description }}</div>
              </template>
            </a-card-meta>
            <div class="plugin-card-footer">
              <StatusTag :tone="plugin.enabled ? 'success' : 'neutral'" :dot="plugin.enabled">
                {{ plugin.enabled ? '已启用' : '未启用' }}
              </StatusTag>
              <a-button type="link" size="small" class="action-link" @click="emit('configure', plugin)">
                配置
              </a-button>
            </div>
          </a-card>
        </a-col>
      </a-row>
      <a-empty v-if="!loading && filteredPlugins.length === 0" description="当前分类下暂无插件" />
    </a-spin>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { computed, ref, watch } from 'vue';
import type { PluginViewItem } from '../../../types/console';
import AppDrawer from '../../../components/AppDrawer.vue';
import StatusTag from '../../../components/StatusTag.vue';

const props = defineProps<{
  open: boolean;
  routeName: string;
  loading: boolean;
  plugins: PluginViewItem[];
}>();

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'configure', plugin: PluginViewItem): void;
}>();

const activeCategory = ref('all');

watch(
  () => props.open,
  (isOpen) => {
    if (isOpen) {
      activeCategory.value = 'all';
    }
  }
);

const filteredPlugins = computed(() => {
  if (activeCategory.value === 'all') {
    return props.plugins;
  }
  return props.plugins.filter((p) => p.category === activeCategory.value);
});
</script>

<style scoped>
.category-switch {
  margin-bottom: var(--space-5);
}

.plugin-card {
  height: 100%;
  border-radius: var(--radius-lg);
}

.plugin-desc {
  height: 36px;
  margin-bottom: var(--space-2);
  overflow: hidden;
  font-size: var(--font-size-xs);
  line-height: 18px;
  color: var(--color-text-tertiary);
}

.plugin-card-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-top: var(--space-3);
}

.action-link {
  padding: 0;
}
</style>
