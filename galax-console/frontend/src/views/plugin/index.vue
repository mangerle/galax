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
        <a-row :gutter="[24, 24]">
          <a-col v-for="plugin in filteredPluginList" :key="plugin.name" :span="6">
            <a-card hoverable class="plugin-card">
              <a-card-meta :title="plugin.title || plugin.name">
                <template #avatar>
                  <a-avatar
                    shape="square"
                    size="large"
                    style="padding: 4px; background: #fafafa; border: 1px solid #f0f0f0; color: #1890ff; font-weight: 600"
                  >{{ plugin.name.charAt(0).toUpperCase() }}</a-avatar>
                </template>
                <template #description>
                  <div class="plugin-desc" :title="plugin.description">
                    {{ plugin.description }}
                  </div>
                </template>
              </a-card-meta>

              <div class="card-status">
                <span class="priority-label">优先级: {{ plugin.priority ?? -100 }}</span>
                <a-tag v-if="plugin.enabled" color="green">已启用</a-tag>
                <a-tag v-else color="default">未启用</a-tag>
              </div>

              <template #actions>
                <a-button type="link" size="small" @click="showConfigureDrawer(plugin)">配置</a-button>
              </template>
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
  height: 250px;
  display: flex;
  flex-direction: column;
  border-radius: 8px;
  overflow: hidden;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
}

.plugin-card :deep(.ant-card-body) {
  flex: 1;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  padding: 20px 20px 16px 20px;
}

.plugin-card :deep(.ant-card-meta) {
  flex: 1;
  display: flex;
}

.plugin-desc {
  display: -webkit-box;
  -webkit-line-clamp: 3;
  -webkit-box-orient: vertical;
  overflow: hidden;
  text-overflow: ellipsis;
  height: 54px;
  line-height: 18px;
  margin-top: 8px;
  font-size: 13px;
  color: rgba(0, 0, 0, 0.45);
}

.card-status {
  margin-top: auto;
  padding-top: 12px;
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.priority-label {
  font-size: 12px;
  color: rgba(0, 0, 0, 0.45);
}

.plugin-card :deep(.ant-card-actions) {
  background: #fafafa;
  border-top: 1px solid #f0f0f0;
}
</style>
