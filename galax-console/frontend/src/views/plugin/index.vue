<template>
  <div class="plugin-page-container">
    <!-- 固定头部：标题与分类过滤栏 -->
    <div class="plugin-header">
      <h3 style="margin-bottom: 24px; font-weight: bold">插件配置</h3>
      <!-- 头部表单与新建插件按钮 -->
      <a-form class="search-form">
        <a-row gutter="24" style="align-items: center">
          <a-col :span="12">
            <!-- 插件分类页签 -->
            <a-radio-group v-model:value="activeCategory" button-style="solid" @change="handleCategoryChange">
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

    <!-- 插件卡片展示区 (独立局部滚动) -->
    <div class="plugin-list-scroll">
      <a-spin :spinning="loading" wrapper-class-name="plugin-spin">
        <a-row :gutter="[24, 24]">
          <a-col v-for="plugin in filteredPluginList" :key="plugin.name" :span="6">
            <a-card hoverable class="plugin-card">
              <a-card-meta :title="plugin.title || plugin.name">
                <template #avatar>
                  <!-- 不使用第三方 CDN 图片:内网控制台向外部请求会泄露客户端 IP,
                       且引入对外部网络的运行时依赖(与头像去 dicebear 同因) -->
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

              <!-- 底部状态栏 -->
              <div class="card-status">
                <span class="priority-label">
                  优先级: {{ plugin.priority || 100 }}
                </span>
                <a-tag v-if="plugin.enabled" color="green">已启用</a-tag>
                <a-tag v-else color="default">未启用</a-tag>
              </div>

              <!-- 底栏动作槽 -->
              <template #actions>
                <a-button type="link" size="small" @click="showConfigureDrawer(plugin)">配置</a-button>
              </template>
            </a-card>
          </a-col>
        </a-row>
      </a-spin>
    </div>



    <!-- 2. 策略具体规则配置抽屉 -->
    <a-drawer
      title="配置策略插件"
      placement="right"
      width="640"
      :open="configDrawerState.visible"
      @close="closeConfigDrawer"
    >
      <div v-if="configDrawerState.plugin" style="margin-bottom: 24px">
        <h4 style="font-weight: bold; margin-bottom: 4px">{{ configDrawerState.plugin.title }}</h4>
        <p style="color: rgba(0,0,0,0.45)">{{ configDrawerState.plugin.description }}</p>
      </div>

      <a-form layout="vertical">
        <!-- 启用状态 -->
        <a-form-item label="插件启用状态">
          <div style="display: flex; justify-content: space-between; align-items: center">
            <span>是否在网关全局激活此策略插件</span>
            <a-switch v-model:checked="configFormState.enabled" />
          </div>
        </a-form-item>

        <!-- 执行优先级 (order) -->
        <a-form-item label="执行优先级 (order)" tooltip="控制全局策略插件的执行顺序。数值越小越优先执行。默认路由级插件的优先级为 0，若希望全局插件在路由插件之前执行，建议将其设置为负数（如 -100）。">
          <a-input-number v-model:value="configFormState.priority" style="width: 100%" placeholder="请输入优先级数值，例如 -100" />
        </a-form-item>

        <!-- 页签切换：表单配置 vs YAML 配置 -->
        <a-tabs v-model:activeKey="activeTabKey" @change="handleTabChange" style="margin-top: 16px">
          <!-- 2.1 动态表单配置页签 -->
          <a-tab-pane key="form" tab="表单配置">
            <div v-if="!isYamlValid" style="margin-bottom: 16px">
              <a-alert message="检测到当前 YAML 语法存在错误，请先切回“YAML配置”进行格式修复以生成表单。" type="warning" show-icon />
            </div>
            
            <div v-else style="padding-top: 8px">
              <!-- Header 统一修饰规则列表 -->
              <div v-if="configDrawerState.plugin?.name === 'Header'">
                <HeaderForm v-model="configFormState.configYaml" />
              </div>

              <!-- ApiSignature -->
              <div v-else-if="configDrawerState.plugin?.name === 'ApiSignature'">
                <ApiSignatureForm v-model="configFormState.configYaml" />
              </div>

              <!-- CircuitBreaker -->
              <div v-else-if="configDrawerState.plugin?.name === 'CircuitBreaker'">
                <CircuitBreakerForm v-model="configFormState.configYaml" />
              </div>

              <!-- Cors -->
              <div v-else-if="configDrawerState.plugin?.name === 'Cors'">
                <CorsForm v-model="configFormState.configYaml" />
              </div>

              <!-- GrayRelease -->
              <div v-else-if="configDrawerState.plugin?.name === 'GrayRelease'">
                <GrayReleaseForm v-model="configFormState.configYaml" />
              </div>

              <!-- IPRestriction -->
              <div v-else-if="configDrawerState.plugin?.name === 'IPRestriction'">
                <IPRestrictionForm v-model="configFormState.configYaml" />
              </div>

              <!-- RateLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'RateLimit'">
                <RateLimitForm v-model="configFormState.configYaml" />
              </div>

              <!-- Redirect -->
              <div v-else-if="configDrawerState.plugin?.name === 'Redirect'">
                <RedirectForm v-model="configFormState.configYaml" />
              </div>



              <!-- Mock -->
              <div v-else-if="configDrawerState.plugin?.name === 'Mock'">
                <MockForm v-model="configFormState.configYaml" />
              </div>

              <!-- RequestId -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestId'">
                <RequestIdForm v-model="configFormState.configYaml" />
              </div>

              <!-- BodySizeLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'BodySizeLimit'">
                <BodySizeLimitForm v-model="configFormState.configYaml" />
              </div>

              <!-- Jwt -->
              <div v-else-if="configDrawerState.plugin?.name === 'Jwt'">
                <JwtForm v-model="configFormState.configYaml" />
              </div>

              <!-- ApiKey -->
              <div v-else-if="configDrawerState.plugin?.name === 'ApiKey'">
                <ApiKeyForm v-model="configFormState.configYaml" />
              </div>

              <!-- BasicAuth -->
              <div v-else-if="configDrawerState.plugin?.name === 'BasicAuth'">
                <BasicAuthForm v-model="configFormState.configYaml" />
              </div>

              <!-- FaultInjection -->
              <div v-else-if="configDrawerState.plugin?.name === 'FaultInjection'">
                <FaultInjectionForm v-model="configFormState.configYaml" />
              </div>

              <!-- TrafficColoration -->
              <div v-else-if="configDrawerState.plugin?.name === 'TrafficColoration'">
                <TrafficColorationForm v-model="configFormState.configYaml" />
              </div>

              <!-- CanarySplit -->
              <div v-else-if="configDrawerState.plugin?.name === 'CanarySplit'">
                <CanarySplitForm v-model="configFormState.configYaml" />
              </div>

              <!-- TrafficMirror -->
              <div v-else-if="configDrawerState.plugin?.name === 'TrafficMirror'">
                <TrafficMirrorForm v-model="configFormState.configYaml" />
              </div>

              <!-- RequestValidator -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestValidator'">
                <RequestValidatorForm v-model="configFormState.configYaml" />
              </div>

              <!-- WafLite -->
              <div v-else-if="configDrawerState.plugin?.name === 'WafLite'">
                <WafLiteForm v-model="configFormState.configYaml" />
              </div>

              <!-- ResponseCache -->
              <div v-else-if="configDrawerState.plugin?.name === 'ResponseCache'">
                <ResponseCacheForm v-model="configFormState.configYaml" />
              </div>

              <!-- Compression -->
              <div v-else-if="configDrawerState.plugin?.name === 'Compression'">
                <CompressionForm v-model="configFormState.configYaml" />
              </div>

              <!-- RequestTransform -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestTransform'">
                <RequestTransformForm v-model="configFormState.configYaml" />
              </div>

              <!-- ResponseTransform -->
              <div v-else-if="configDrawerState.plugin?.name === 'ResponseTransform'">
                <ResponseTransformForm v-model="configFormState.configYaml" />
              </div>

              <!-- TimeBasedAccess -->
              <div v-else-if="configDrawerState.plugin?.name === 'TimeBasedAccess'">
                <TimeBasedAccessForm v-model="configFormState.configYaml" />
              </div>

              <!-- DebugHeaders -->
              <div v-else-if="configDrawerState.plugin?.name === 'DebugHeaders'">
                <DebugHeadersForm v-model="configFormState.configYaml" />
              </div>

              <!-- ConcurrencyLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'ConcurrencyLimit'">
                <ConcurrencyLimitForm v-model="configFormState.configYaml" />
              </div>

              <!-- RequestDecompression -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestDecompression'">
                <RequestDecompressionForm v-model="configFormState.configYaml" />
              </div>

              <!-- AdaptiveConcurrency -->
              <div v-else-if="configDrawerState.plugin?.name === 'AdaptiveConcurrency'">
                <AdaptiveConcurrencyForm v-model="configFormState.configYaml" />
              </div>

              <!-- TrafficLane -->
              <div v-else-if="configDrawerState.plugin?.name === 'TrafficLane'">
                <TrafficLaneForm v-model="configFormState.configYaml" />
              </div>

              <!-- GrpcGovernance -->
              <div v-else-if="configDrawerState.plugin?.name === 'GrpcGovernance'">
                <GrpcGovernanceForm v-model="configFormState.configYaml" />
              </div>

              <!-- 其它通用插件兜底提示 -->
              <div v-else>
                <a-empty description="该自定义插件未定义表单 Schema，请使用“YAML配置”进行文本修改" />
              </div>
            </div>
          </a-tab-pane>

          <!-- 2.2 YAML 文本配置页签 (实时双向同步) -->
          <a-tab-pane key="yaml" tab="YAML配置">
            <a-form-item label="YAML 参数">
              <template #extra>
                请输入标准格式的 YAML 内容进行参数修改。
              </template>
              <a-textarea
                v-model:value="configFormState.configYaml"
                :rows="12"
                style="font-family: monospace; font-size: 13px"
                placeholder="# 请输入 YAML 配置"
                @blur="handleYamlBlur"
              />
            </a-form-item>
          </a-tab-pane>
        </a-tabs>
      </a-form>
      
      <template #extra>
        <a-space>
          <a-button @click="closeConfigDrawer">取消</a-button>
          <a-button type="primary" @click="handleConfigSubmit">保存配置</a-button>
        </a-space>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, ref } from 'vue';
import { message } from 'ant-design-vue';
import { RedoOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import * as jsYaml from 'js-yaml';
import JwtForm from './components/JwtForm.vue';
import GrayReleaseForm from './components/GrayReleaseForm.vue';
import RedirectForm from './components/RedirectForm.vue';
import RequestIdForm from './components/RequestIdForm.vue';
import BodySizeLimitForm from './components/BodySizeLimitForm.vue';
import CorsForm from './components/CorsForm.vue';
import IPRestrictionForm from './components/IPRestrictionForm.vue';
import ApiSignatureForm from './components/ApiSignatureForm.vue';
import HeaderForm from './components/HeaderForm.vue';
import CircuitBreakerForm from './components/CircuitBreakerForm.vue';
import RateLimitForm from './components/RateLimitForm.vue';
import MockForm from './components/MockForm.vue';
import ApiKeyForm from './components/ApiKeyForm.vue';
import BasicAuthForm from './components/BasicAuthForm.vue';
import FaultInjectionForm from './components/FaultInjectionForm.vue';
import TrafficColorationForm from './components/TrafficColorationForm.vue';
import CanarySplitForm from './components/CanarySplitForm.vue';
import TrafficMirrorForm from './components/TrafficMirrorForm.vue';
import RequestValidatorForm from './components/RequestValidatorForm.vue';
import WafLiteForm from './components/WafLiteForm.vue';
import ResponseCacheForm from './components/ResponseCacheForm.vue';
import CompressionForm from './components/CompressionForm.vue';
import RequestTransformForm from './components/RequestTransformForm.vue';
import ResponseTransformForm from './components/ResponseTransformForm.vue';
import TimeBasedAccessForm from './components/TimeBasedAccessForm.vue';
import DebugHeadersForm from './components/DebugHeadersForm.vue';
import ConcurrencyLimitForm from './components/ConcurrencyLimitForm.vue';
import RequestDecompressionForm from './components/RequestDecompressionForm.vue';
import AdaptiveConcurrencyForm from './components/AdaptiveConcurrencyForm.vue';
import TrafficLaneForm from './components/TrafficLaneForm.vue';
import GrpcGovernanceForm from './components/GrpcGovernanceForm.vue';












const loading = ref(false);
const activeCategory = ref('all');
const rawPluginList = ref<any[]>([]);
const filteredPluginList = ref<any[]>([]);



// 2. 策略参数配置表单状态
const configDrawerState = ref<{ visible: boolean; plugin: any | null }>({
  visible: false,
  plugin: null
});
const configFormState = ref({
  enabled: false,
  configYaml: '',
  priority: -100
});

const activeTabKey = ref('form');
const isYamlValid = ref(true);

// 各类网关插件的表单状态已迁移至独立的 components/*Form.vue 组件



const fetchPlugins = async () => {
  loading.value = true;
  try {
    const res = await request.get('/global-plugins') as any[];
    rawPluginList.value = res || [];
    handleCategoryChange();
  } catch (error) {
    message.error('加载插件列表失败');
  } finally {
    loading.value = false;
  }
};

const handleCategoryChange = () => {
  if (activeCategory.value === 'all') {
    filteredPluginList.value = [...rawPluginList.value];
  } else {
    filteredPluginList.value = rawPluginList.value.filter(
      (p) => p.category === activeCategory.value
    );
  }
};



// 2. 策略参数配置与双向转换机制
const showConfigureDrawer = (plugin: any) => {
  configDrawerState.value.visible = true;
  configDrawerState.value.plugin = plugin;
  configFormState.value.enabled = plugin.enabled;
  configFormState.value.priority = plugin.priority !== undefined ? plugin.priority : -100;
  
  // 载入默认配置
  let defaultYaml = '';
  if (plugin.name === 'Header') {
    defaultYaml = ''; // Header 由独立组件自管默认值
  } else if (plugin.name === 'ApiSignature') {
    defaultYaml = ''; // ApiSignature 由独立组件自管默认值
  } else if (plugin.name === 'CircuitBreaker') {
    defaultYaml = ''; // CircuitBreaker 由独立组件自管默认值
  } else if (plugin.name === 'Cors') {
    defaultYaml = ''; // Cors 由独立组件自管默认值
  } else if (plugin.name === 'GrayRelease') {
    defaultYaml = ''; // GrayRelease 由独立组件自管默认值
  } else if (plugin.name === 'IPRestriction') {
    defaultYaml = ''; // IPRestriction 由独立组件自管默认值
  } else if (plugin.name === 'RateLimit') {
    defaultYaml = ''; // RateLimit 由独立组件自管默认值
  } else if (plugin.name === 'Redirect') {
    defaultYaml = ''; // Redirect 由独立组件自管默认值
  } else if (plugin.name === 'Mock') {
    defaultYaml = ''; // Mock 由独立组件自管默认值
  } else if (plugin.name === 'RequestId') {
    defaultYaml = ''; // RequestId 由独立组件自管默认值
  } else if (plugin.name === 'BodySizeLimit') {
    defaultYaml = ''; // BodySizeLimit 由独立组件自管默认值
  } else if (plugin.name === 'Jwt') {
    defaultYaml = ''; // Jwt 由独立的 JwtForm 组件自管默认值(空配置时 emit 默认 YAML)
  } else if (plugin.name === 'ApiKey') {
    defaultYaml = ''; // ApiKey 由独立的 ApiKeyForm 组件自管默认值
  } else if (
    plugin.name === 'CanarySplit' ||
    plugin.name === 'TrafficColoration' ||
    plugin.name === 'TrafficLane' ||
    plugin.name === 'AdaptiveConcurrency' ||
    plugin.name === 'GrpcGovernance' ||
    plugin.name === 'FaultInjection'
  ) {
    defaultYaml = ''; // 由独立 Form 组件自管默认值(空配置时 emit 默认 YAML)
  } else {
    // 仅未定义表单的「自定义插件」才给占位提示配置
    defaultYaml = `config:\n  key: value`;
  }

  configFormState.value.configYaml = plugin.configYaml || defaultYaml;
  activeTabKey.value = 'form';
  
  // 初始将 YAML 转成表单状态
  syncYamlToForm(configFormState.value.configYaml, plugin.name);
};

const closeConfigDrawer = () => {
  configDrawerState.value.visible = false;
  configDrawerState.value.plugin = null;
};

const handleTabChange = (key: string) => {
  const pluginName = configDrawerState.value.plugin?.name;
  if (!pluginName) return;

  if (key === 'form') {
    syncYamlToForm(configFormState.value.configYaml, pluginName);
  } else if (key === 'yaml') {
    syncFormToYaml();
  }
};

const handleYamlBlur = () => {
  const pluginName = configDrawerState.value.plugin?.name;
  if (pluginName) {
    syncYamlToForm(configFormState.value.configYaml, pluginName);
  }
};

// 解析 YAML 转换为表单字段 (解构绑定)
const syncYamlToForm = (yamlStr: string, _pluginName?: string) => {
  // 空配置(独立表单组件自管默认值)视为有效,跳过 jsYaml.load:
  // js-yaml 对空字符串会抛 "expected a document, but the input is empty"
  if (!yamlStr || !yamlStr.trim()) {
    isYamlValid.value = true;
    return;
  }
  try {
    jsYaml.load(yamlStr);
    isYamlValid.value = true;
  } catch (e) {
    isYamlValid.value = false;
  }
};

// 序列化表单字段生成最新的 YAML
const syncFormToYaml = () => {
  // 所有插件已由独立表单组件通过 v-model 自管 YAML 双向同步,
  // 此函数保留为空实现以兼容 handleTabChange / handleConfigSubmit 的调用。
};


const handleConfigSubmit = async () => {
  try {
    if (activeTabKey.value === 'form') {
      syncFormToYaml();
    }

    // 未开启启用状态时:若插件原本就未启用,保存不会落盘,提示并阻止;
    // 若插件原本已启用,则视为「禁用」操作,允许提交并提示已禁用。
    if (!configFormState.value.enabled && !configDrawerState.value.plugin?.enabled) {
      message.warning('请先开启「插件启用状态」,否则配置不会保存到配置文件');
      return;
    }

    const payload = {
      enabled: configFormState.value.enabled,
      configYaml: configFormState.value.configYaml,
      priority: configFormState.value.priority
    };

    await request.put(`/global-plugins/${configDrawerState.value.plugin.name}`, payload);

    if (configFormState.value.enabled) {
      message.success('全局策略配置保存成功');
    } else {
      message.success('插件已禁用,配置已从配置文件移除');
    }

    closeConfigDrawer();
    fetchPlugins();
  } catch (error) {
    console.error(error);
    // 后端保存前预检会返回 400 + 具体原因(如插件配置缺必填字段),透传给用户
    const detail = (error as any)?.response?.data?.message;
    message.error(detail ? `保存全局策略配置失败: ${detail}` : '保存全局策略配置失败');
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

/* 自定义卡片列表区域滚动条（增强对比度与轨道底色） */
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

.action-placeholder {
  display: inline-block;
  font-size: 12px;
  color: rgba(0, 0, 0, 0.25);
  cursor: default;
}

</style>
