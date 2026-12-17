<template>
  <AppDrawer
    :title="`路由插件配置：${routeName}`"
    :width="700"
    :open="open"
    @close="emit('close')"
  >
    <a-spin :spinning="loading">
      <a-radio-group
        v-model:value="activeCategory"
        button-style="solid"
        style="margin-bottom: 20px"
      >
        <a-radio-button value="all">全部</a-radio-button>
        <a-radio-button value="auth">认证授权</a-radio-button>
        <a-radio-button value="security">安全防护</a-radio-button>
        <a-radio-button value="traffic">流量控制</a-radio-button>
      </a-radio-group>

      <a-row :gutter="[16, 16]">
        <a-col v-for="plugin in filteredPlugins" :key="plugin.name" :xs="24" :sm="12">
          <a-card hoverable size="small" style="height: 100%">
            <a-card-meta :title="plugin.title">
              <template #description>
                <div
                  style="font-size: 12px; color: rgba(0, 0, 0, 0.45); margin-bottom: 8px; height: 36px; overflow: hidden;"
                >
                  {{ plugin.description }}
                </div>
              </template>
            </a-card-meta>
            <div style="display: flex; justify-content: space-between; align-items: center; margin-top: 12px">
              <a-tag :color="plugin.enabled ? 'green' : 'default'">
                {{ plugin.enabled ? '已启用' : '未启用' }}
              </a-tag>
              <a-button type="link" size="small" @click="emit('configure', plugin)">配置</a-button>
            </div>
          </a-card>
        </a-col>
      </a-row>
    </a-spin>
  </AppDrawer>

</template>

<script lang="ts" setup>
import { computed, ref, watch } from 'vue';
import type { PluginViewItem } from '../../../types/console';
import AppDrawer from '../../../components/AppDrawer.vue';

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
