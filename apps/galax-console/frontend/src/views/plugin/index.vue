<template>
  <div class="plugin-page-container">
    <!-- 固定头部：标题与分类过滤栏 -->
    <div class="plugin-header">
      <h3 style="margin-bottom: 24px; font-weight: bold">插件配置</h3>
      <a-form class="search-form">
        <a-row gutter="24" style="align-items: center">
          <a-col :span="12">
            <a-radio-group v-model:value="activeCategory" button-style="solid">
              <a-radio-button value="all">全部</a-radio-button>
              <a-radio-button value="auth">认证授权</a-radio-button>
              <a-radio-button value="security">安全防护</a-radio-button>
              <a-radio-button value="traffic">流量控制</a-radio-button>
            </a-radio-group>
          </a-col>
          <a-col :span="12" style="text-align: right">
            <a-space>
              <a-button @click="fetchPlugins">
                <template #icon><RedoOutlined /></template>
              </a-button>
            </a-space>
          </a-col>
        </a-row>
      </a-form>
    </div>

    <!-- 插件卡片展示区 -->
    <div class="plugin-list-scroll">
      <a-spin :spinning="loading" wrapper-class-name="plugin-spin">
        <a-row :gutter="[20, 20]">
          <a-col v-for="plugin in filteredPluginList" :key="plugin.name" :span="6">
            <a-card
              hoverable
              class="plugin-card"
              :class="`tone-${resolvePluginTone(plugin.category)}`"
            >
              <div class="card-header">
                <div class="plugin-icon" aria-hidden="true">
                  <component :is="resolvePluginIcon(plugin.name)" />
                </div>
                <a-tag :color="plugin.enabled ? 'green' : 'default'" class="status-tag">
                  {{ plugin.enabled ? '已启用' : '未启用' }}
                </a-tag>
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

    <!-- 统一策略插件配置抽屉 -->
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
import { message } from 'ant-design-vue';
import { RedoOutlined } from '@ant-design/icons-vue';
import { pluginApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { PluginConfigPayload, PluginViewItem } from '../../types/console';
import PluginConfigDrawer from '../../components/PluginConfigDrawer.vue';
import { resolvePluginIcon, resolvePluginTone } from './pluginVisuals';

const loading = ref(false);
const submitting = ref(false);
const activeCategory = ref('all');
const rawPluginList = ref<PluginViewItem[]>([]);
const drawerVisible = ref(false);
const selectedPlugin = ref<PluginViewItem | null>(null);

const filteredPluginList = computed(() => {
  if (activeCategory.value === 'all') {
    return rawPluginList.value;
  }
  return rawPluginList.value.filter((p) => p.category === activeCategory.value);
});

const fetchPlugins = async () => {
  loading.value = true;
  try {
    rawPluginList.value = (await pluginApi.listGlobal()) || [];
  } catch (error) {
    message.error(getErrorMessage(error, '加载插件列表失败'));
  } finally {
    loading.value = false;
  }
};

const showConfigureDrawer = (plugin: PluginViewItem) => {
  selectedPlugin.value = plugin;
  drawerVisible.value = true;
};

const closeConfigDrawer = () => {
  drawerVisible.value = false;
  selectedPlugin.value = null;
};

const handleConfigSubmit = async (payload: PluginConfigPayload) => {
  if (!selectedPlugin.value) return;
  submitting.value = true;
  try {
    await pluginApi.updateGlobal(selectedPlugin.value.name, payload);
    if (payload.enabled) {
      message.success('全局策略配置保存成功');
    } else {
      message.success('插件已禁用，配置已从配置文件移除');
    }
    closeConfigDrawer();
    await fetchPlugins();
  } catch (error) {
    message.error(`保存全局策略配置失败: ${getErrorMessage(error, '未知错误')}`);
  } finally {
    submitting.value = false;
  }
};

onMounted(() => {
  fetchPlugins();
});
</script>

<style scoped>
.plugin-page-container {
  height: 100%;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.plugin-header {
  flex: 0 0 auto;
}

.plugin-list-scroll {
  flex: 1;
  overflow-y: auto;
  overflow-x: hidden;
  padding: 4px 8px 12px 2px;
  margin: -4px -8px 0 -2px;
  scrollbar-width: thin;
  scrollbar-color: rgba(0, 0, 0, 0.25) rgba(0, 0, 0, 0.03);
}

.plugin-list-scroll::-webkit-scrollbar {
  width: 6px;
}

.plugin-list-scroll::-webkit-scrollbar-track {
  background: rgba(0, 0, 0, 0.03);
  border-radius: 3px;
}

.plugin-list-scroll::-webkit-scrollbar-thumb {
  background: rgba(0, 0, 0, 0.25);
  border-radius: 3px;
  transition: background 0.2s ease;
}

.plugin-list-scroll::-webkit-scrollbar-thumb:hover {
  background: rgba(0, 0, 0, 0.45);
}

:deep(.plugin-spin) {
  min-height: 100%;
}

:deep(.plugin-spin .ant-spin-container) {
  min-height: 100%;
}

.search-form {
  background: #fafafa;
  padding: 16px;
  border-radius: 8px;
  margin-bottom: 24px;
  border: 1px solid #f0f0f0;
}

.plugin-card {
  height: 100%;
  min-height: 244px;
  display: flex;
  flex-direction: column;
  border-radius: 12px;
  border: 1px solid #f0f0f0;
  box-shadow: 0 1px 3px rgba(15, 23, 42, 0.04);
  transition: border-color 0.2s ease, box-shadow 0.2s ease, transform 0.2s ease;
}

.plugin-card:hover {
  transform: translateY(-2px);
  border-color: #d6e4ff;
  box-shadow: 0 8px 20px rgba(15, 23, 42, 0.08);
}

.plugin-card :deep(.ant-card-body) {
  flex: 1;
  height: 100%;
  display: flex;
  flex-direction: column;
  padding: 18px 20px 14px;
}

.card-header {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 12px;
}

.plugin-icon {
  width: 42px;
  height: 42px;
  border-radius: 12px;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 20px;
  flex-shrink: 0;
}

.tone-auth .plugin-icon {
  color: #1677ff;
  background: rgba(22, 119, 255, 0.1);
}

.tone-security .plugin-icon {
  color: #fa541c;
  background: rgba(250, 84, 28, 0.1);
}

.tone-traffic .plugin-icon {
  color: #13a8a8;
  background: rgba(19, 168, 168, 0.1);
}

.tone-default .plugin-icon {
  color: #595959;
  background: rgba(0, 0, 0, 0.05);
}

.status-tag {
  margin-inline-end: 0;
}

.plugin-title {
  font-size: 15px;
  font-weight: 600;
  line-height: 22px;
  color: #1f1f1f;
  min-height: 44px;
  margin-bottom: 6px;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
  overflow-wrap: anywhere;
}

.plugin-desc {
  font-size: 13px;
  line-height: 20px;
  color: rgba(0, 0, 0, 0.45);
  min-height: 60px;
  margin-bottom: 12px;
  display: -webkit-box;
  -webkit-line-clamp: 3;
  -webkit-box-orient: vertical;
  overflow: hidden;
  overflow-wrap: anywhere;
}

.card-footer {
  margin-top: auto;
  padding-top: 12px;
  border-top: 1px solid #f0f0f0;
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.priority-label {
  font-size: 12px;
  color: rgba(0, 0, 0, 0.45);
}

.config-link {
  padding: 0;
  height: auto;
  font-weight: 500;
}
</style>
