<template>
  <div>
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

    <!-- 插件卡片展示区 -->
    <a-spin :spinning="loading">
      <a-row :gutter="[24, 24]">
        <a-col v-for="plugin in filteredPluginList" :key="plugin.name" :span="6">
          <a-card hoverable class="plugin-card">
            <a-card-meta :title="plugin.title || plugin.name">
              <template #avatar>
                <a-avatar
                  shape="square"
                  size="large"
                  src="https://img.alicdn.com/tfs/TB1L1t1QXXXXXaXaXXXXXXXXXXX-400-400.png"
                  style="padding: 4px; background: #fafafa; border: 1px solid #f0f0f0"
                />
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
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="响应状态码">
                      <a-input-number v-model:value="mockFormState.status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="Content-Type">
                      <a-input v-model:value="mockFormState.content_type" placeholder="例如: application/json" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-form-item label="响应体">
                  <a-textarea v-model:value="mockFormState.body" :rows="4" placeholder='例如: {"code":0,"msg":"ok"}' @change="syncFormToYaml" />
                </a-form-item>
                <div style="font-weight: bold; margin-bottom: 12px">额外响应头：</div>
                <div class="factor-table">
                  <a-row class="factor-header" :gutter="8">
                    <a-col :span="10">Header 键</a-col>
                    <a-col :span="11">Header 值</a-col>
                    <a-col :span="3" style="text-align: center">操作</a-col>
                  </a-row>
                  <div v-if="mockFormState.headers.length === 0" class="factor-empty">
                    <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
                  </div>
                  <a-row v-else v-for="(item, index) in mockFormState.headers" :key="index" class="factor-row" :gutter="8">
                    <a-col :span="10">
                      <a-input v-model:value="item.key" placeholder="例如: X-Mock" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="11">
                      <a-input v-model:value="item.value" placeholder="例如: true" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="3" style="text-align: center">
                      <a-button type="link" danger @click="removeMockHeader(index)" style="padding: 0">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <div style="margin-top: 8px">
                  <span class="add-param-btn" @click="addMockHeader">
                    <PlusOutlined style="margin-right: 4px" />添加响应头
                  </span>
                </div>
                <a-form-item label="响应延迟" style="margin-top: 16px">
                  <a-radio-group v-model:value="mockFormState.delay_mode" button-style="solid" @change="syncFormToYaml" style="width: 100%">
                    <a-radio-button value="none" style="width: 33.33%; text-align: center">不延迟</a-radio-button>
                    <a-radio-button value="fixed" style="width: 33.33%; text-align: center">固定延迟</a-radio-button>
                    <a-radio-button value="random" style="width: 33.34%; text-align: center">随机延迟</a-radio-button>
                  </a-radio-group>
                </a-form-item>
                <a-form-item v-if="mockFormState.delay_mode === 'fixed'" label="延迟时间 (毫秒)">
                  <a-input-number v-model:value="mockFormState.delay_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
                <div v-else-if="mockFormState.delay_mode === 'random'">
                  <a-row :gutter="16">
                    <a-col :span="12">
                      <a-form-item label="最小延迟 (毫秒)">
                        <a-input-number v-model:value="mockFormState.delay_min_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="12">
                      <a-form-item label="最大延迟 (毫秒)">
                        <a-input-number v-model:value="mockFormState.delay_max_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                  </a-row>
                </div>
              </div>

              <!-- RequestId -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestId'">
                <RequestIdForm v-model="configFormState.configYaml" />
              </div>

              <!-- RequestSizeLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestSizeLimit'">
                <RequestSizeLimitForm v-model="configFormState.configYaml" />
              </div>

              <!-- Jwt -->
              <div v-else-if="configDrawerState.plugin?.name === 'Jwt'">
                <JwtForm v-model="configFormState.configYaml" />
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
import { onMounted, reactive, ref } from 'vue';
import { message, Empty } from 'ant-design-vue';
import { RedoOutlined, DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import * as jsYaml from 'js-yaml';
import JwtForm from './components/JwtForm.vue';
import GrayReleaseForm from './components/GrayReleaseForm.vue';
import RedirectForm from './components/RedirectForm.vue';
import RequestIdForm from './components/RequestIdForm.vue';
import RequestSizeLimitForm from './components/RequestSizeLimitForm.vue';
import CorsForm from './components/CorsForm.vue';
import IPRestrictionForm from './components/IPRestrictionForm.vue';
import ApiSignatureForm from './components/ApiSignatureForm.vue';
import HeaderForm from './components/HeaderForm.vue';
import CircuitBreakerForm from './components/CircuitBreakerForm.vue';
import RateLimitForm from './components/RateLimitForm.vue';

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

// 各类网关插件的表单响应式状态


const mockFormState = reactive({
  status: 200,
  body: '',
  content_type: 'application/json',
  headers: [] as { key: string; value: string }[],
  delay_mode: 'none' as 'none' | 'fixed' | 'random',
  delay_ms: 0,
  delay_min_ms: 0,
  delay_max_ms: 0
});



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
    defaultYaml = `status: 200\nbody: '{"code":0,"msg":"ok"}'\ncontent_type: application/json`;
  } else if (plugin.name === 'RequestId') {
    defaultYaml = ''; // RequestId 由独立组件自管默认值
  } else if (plugin.name === 'RequestSizeLimit') {
    defaultYaml = ''; // RequestSizeLimit 由独立组件自管默认值
  } else if (plugin.name === 'Jwt') {
    defaultYaml = ''; // Jwt 由独立的 JwtForm 组件自管默认值(空配置时 emit 默认 YAML)
  } else {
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
const syncYamlToForm = (yamlStr: string, pluginName: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (pluginName === 'Mock') {
      mockFormState.status = obj?.status ?? 200;
      mockFormState.body = obj?.body ?? '';
      mockFormState.content_type = obj?.content_type ?? 'application/json';
      mockFormState.headers = Object.entries(obj?.headers || {}).map(([k, v]) => ({ key: k, value: String(v) }));
      const delay = obj?.delay;
      if (!delay) {
        mockFormState.delay_mode = 'none';
      } else if (delay.mode === 'fixed') {
        mockFormState.delay_mode = 'fixed';
        mockFormState.delay_ms = delay.ms ?? 0;
      } else if (delay.mode === 'random') {
        mockFormState.delay_mode = 'random';
        mockFormState.delay_min_ms = delay.min_ms ?? 0;
        mockFormState.delay_max_ms = delay.max_ms ?? 0;
      }
    }
    isYamlValid.value = true;
  } catch (e) {
    isYamlValid.value = false;
  }
};

// 序列化表单字段生成最新的 YAML
const syncFormToYaml = () => {
  const pluginName = configDrawerState.value.plugin?.name;
  if (!pluginName || !isYamlValid.value) return;

  let obj: any = {};
  if (pluginName === 'Mock') {
    obj = {
      status: mockFormState.status,
      body: mockFormState.body,
      content_type: mockFormState.content_type
    };
    const headersMap: Record<string, string> = {};
    mockFormState.headers.forEach(item => {
      if (item.key.trim()) {
        headersMap[item.key.trim()] = item.value;
      }
    });
    if (Object.keys(headersMap).length > 0) {
      obj.headers = headersMap;
    }
    if (mockFormState.delay_mode === 'fixed') {
      obj.delay = { mode: 'fixed', ms: mockFormState.delay_ms };
    } else if (mockFormState.delay_mode === 'random') {
      obj.delay = { mode: 'random', min_ms: mockFormState.delay_min_ms, max_ms: mockFormState.delay_max_ms };
    }
  } else {
    return;
  }
  
  try {
    configFormState.value.configYaml = jsYaml.dump(obj);
  } catch (e) {
    console.error(e);
  }
};


const addMockHeader = () => {
  mockFormState.headers.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeMockHeader = (index: number) => {
  mockFormState.headers.splice(index, 1);
  syncFormToYaml();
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
    message.error('保存全局策略配置失败');
  }
};

onMounted(() => {
  fetchPlugins();
});
</script>

<style scoped>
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

.dynamic-form-row {
  border: 1px solid #f0f0f0;
  padding: 12px 16px 0 16px;
  border-radius: 6px;
  background: #fafafa;
  margin-bottom: 12px;
}

.factor-table {
  border: 1px solid #f0f0f0;
  border-radius: 4px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: #fafafa;
  padding: 8px 12px;
  font-weight: bold;
  border-bottom: 1px solid #e8e8e8;
  font-size: 13px;
  color: rgba(0, 0, 0, 0.85);
}

.factor-row {
  padding: 8px 12px;
  border-bottom: 1px solid #f0f0f0;
  align-items: center;
}

.factor-row:last-child {
  border-bottom: none;
}

/* 暂无数据面板微调，保持其轻量与紧凑 */
.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: #fff;
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}

/* 极简蓝色添加按钮 */
.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  user-select: none;
  transition: color 0.3s;
}

.add-param-btn:hover {
  color: #40a9ff;
}
</style>
