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
            <a-radio-button value="auth">认证授权 (Auth)</a-radio-button>
            <a-radio-button value="security">安全防护 (Security)</a-radio-button>
            <a-radio-button value="traffic">流量控制 (Traffic)</a-radio-button>
          </a-radio-group>
        </a-col>
        <a-col :span="12" style="text-align: right">
          <a-space>
            <a-button type="primary" @click="showCreateDrawer">添加自定义插件</a-button>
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
              <a-popconfirm
                v-if="!plugin.builtIn"
                title="确定卸载此自定义插件吗？"
                ok-text="确认"
                cancel-text="取消"
                @confirm="handleDelete(plugin.name)"
              >
                <a-button type="link" size="small" danger>卸载</a-button>
              </a-popconfirm>
              <span v-else class="action-placeholder">Built-in</span>
            </template>
          </a-card>
        </a-col>
      </a-row>
    </a-spin>

    <!-- 1. 添加/编辑 Wasm 插件抽屉 -->
    <a-drawer
      :title="pluginDrawerState.isEdit ? '编辑自定义插件' : '添加自定义插件'"
      placement="right"
      width="560"
      :open="pluginDrawerState.visible"
      @close="closePluginDrawer"
    >
      <a-form :model="pluginFormState" ref="pluginFormRef" layout="vertical">
        <a-form-item
          name="name"
          label="插件标识 (Unique Key)"
          :rules="[
            { required: true, message: '请输入插件英文标识' },
            { pattern: /^[a-z0-9][a-z0-9.-]*$/, message: '仅支持小写字母、数字和中划线' }
          ]"
        >
          <a-input v-model:value="pluginFormState.name" placeholder="例如: ip-restriction" :disabled="pluginDrawerState.isEdit" />
        </a-form-item>
        <a-form-item
          name="title"
          label="插件中文名称"
          :rules="[{ required: true, message: '请输入插件中文名称' }]"
        >
          <a-input v-model:value="pluginFormState.title" placeholder="例如: IP 访问控制" />
        </a-form-item>
        <a-form-item
          name="category"
          label="插件分类"
          :rules="[{ required: true, message: '请选择插件分类' }]"
        >
          <a-select v-model:value="pluginFormState.category" placeholder="请选择分类">
            <a-select-option value="auth">认证授权 (Auth)</a-select-option>
            <a-select-option value="security">安全防护 (Security)</a-select-option>
            <a-select-option value="traffic">流量控制 (Traffic)</a-select-option>
          </a-select>
        </a-form-item>
        <a-form-item
          name="image"
          label="Wasm 镜像地址"
          :rules="[{ required: true, message: '请输入 OCI 镜像地址' }]"
        >
          <a-input v-model:value="pluginFormState.image" placeholder="例如: registry.cn-hangzhou.aliyuncs.com/galax/ip-restriction:v1.0" />
        </a-form-item>
        <a-form-item
          name="priority"
          label="执行优先级"
          :rules="[{ required: true, message: '请输入优先级' }]"
        >
          <a-input-number v-model:value="pluginFormState.priority" :min="1" :max="10000" style="width: 100%" />
        </a-form-item>
        <a-form-item
          name="description"
          label="插件功能描述"
          :rules="[{ required: true, message: '请输入插件描述' }]"
        >
          <a-textarea v-model:value="pluginFormState.description" :rows="3" placeholder="简要描述插件的功能作用..." />
        </a-form-item>
      </a-form>
      <template #extra>
        <a-space>
          <a-button @click="closePluginDrawer">取消</a-button>
          <a-button type="primary" @click="handlePluginSubmit">确认</a-button>
        </a-space>
      </template>
    </a-drawer>

    <!-- 2. 策略具体规则配置抽屉 (1:1 还原表单配置与 YAML 配置双向切换与生成的 Premium 质感) -->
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

        <!-- 页签切换：表单配置 vs YAML 配置 -->
        <a-tabs v-model:activeKey="activeTabKey" @change="handleTabChange" style="margin-top: 16px">
          <!-- 2.1 动态表单配置页签 -->
          <a-tab-pane key="form" tab="表单配置">
            <div v-if="!isYamlValid" style="margin-bottom: 16px">
              <a-alert message="检测到当前 YAML 语法存在错误，请先切回“YAML配置”进行格式修复以生成表单。" type="warning" show-icon />
            </div>
            
            <div v-else style="padding-top: 8px">
              <!-- 统一键值对映射表单 -->
              <div v-if="['AddRequestHeader', 'AddResponseHeader', 'SetRequestHeader', 'SetResponseHeader'].includes(configDrawerState.plugin?.name)">
                <div style="font-weight: bold; margin-bottom: 12px">Header 键值对映射：</div>
                <div v-for="(item, index) in headersFormState.items" :key="index" class="dynamic-form-row">
                  <a-row :gutter="12" style="align-items: center; margin-bottom: 12px">
                    <a-col :span="10">
                      <a-form-item label="Header 键" style="margin-bottom: 0">
                        <a-input v-model:value="item.key" placeholder="例如: X-Custom-Header" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="11">
                      <a-form-item label="Header 值" style="margin-bottom: 0">
                        <a-input v-model:value="item.value" placeholder="例如: value" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="3" style="text-align: center; padding-top: 24px">
                      <a-button danger type="link" @click="removeHeaderItem(index)">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <a-button type="dashed" block @click="addHeaderItem" style="margin-top: 8px">
                  <template #icon><PlusOutlined /></template>
                  添加 Header 项
                </a-button>
              </div>

              <!-- ApiSignature -->
              <div v-else-if="configDrawerState.plugin?.name === 'ApiSignature'">
                <a-form-item label="允许的时钟偏差 (单位: 秒)">
                  <a-input-number v-model:value="apiSignatureFormState.clock_skew_seconds" :min="0" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
                <div style="font-weight: bold; margin-bottom: 12px">App Key 与 Secret 映射：</div>
                <div v-for="(item, index) in apiSignatureFormState.app_secrets" :key="index" class="dynamic-form-row">
                  <a-row :gutter="12" style="align-items: center; margin-bottom: 12px">
                    <a-col :span="10">
                      <a-form-item label="App Key" style="margin-bottom: 0">
                        <a-input v-model:value="item.key" placeholder="例如: my_app_key" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="11">
                      <a-form-item label="Secret" style="margin-bottom: 0">
                        <a-input v-model:value="item.value" placeholder="例如: my_app_secret" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="3" style="text-align: center; padding-top: 24px">
                      <a-button danger type="link" @click="removeAppSecretItem(index)">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <a-button type="dashed" block @click="addAppSecretItem" style="margin-top: 8px">
                  <template #icon><PlusOutlined /></template>
                  添加秘钥项
                </a-button>
              </div>

              <!-- CircuitBreaker -->
              <div v-else-if="configDrawerState.plugin?.name === 'CircuitBreaker'">
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="失败率触发阈值 (0 ~ 1)">
                      <a-input-number v-model:value="circuitBreakerFormState.failure_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="慢调用率触发阈值 (0 ~ 1)">
                      <a-input-number v-model:value="circuitBreakerFormState.slow_call_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="慢调用判定时间 (毫秒)">
                      <a-input-number v-model:value="circuitBreakerFormState.slow_call_duration_ms" :min="0" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="滑动窗口记录大小">
                      <a-input-number v-model:value="circuitBreakerFormState.sliding_window_size" :min="1" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="最小触发熔断调用次数">
                      <a-input-number v-model:value="circuitBreakerFormState.minimum_number_of_calls" :min="1" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="熔断打开等待恢复时长 (秒)">
                      <a-input-number v-model:value="circuitBreakerFormState.wait_duration_in_open_state" :min="1" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-form-item label="半开状态探测超时时间 (毫秒)">
                  <a-input-number v-model:value="circuitBreakerFormState.probe_timeout_ms" :min="1" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="降级 HTTP 状态码">
                  <a-input-number v-model:value="circuitBreakerFormState.fallback_status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="降级返回响应体 (JSON 字符串)">
                  <a-textarea v-model:value="circuitBreakerFormState.fallback_body" :rows="3" placeholder='例如: {"error": "Service Unavailable"}' @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- Cors -->
              <div v-else-if="configDrawerState.plugin?.name === 'Cors'">
                <a-form-item label="允许的 Origin (跨域源)">
                  <a-select v-model:value="corsFormState.allow_origins" mode="tags" style="width: 100%" placeholder="输入域名并按回车，例如: https://example.com" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="允许的 HTTP 请求方法">
                  <a-select v-model:value="corsFormState.allow_methods" mode="multiple" style="width: 100%" placeholder="请选择或输入允许的 HTTP 方法" @change="syncFormToYaml">
                    <a-select-option value="GET">GET</a-select-option>
                    <a-select-option value="POST">POST</a-select-option>
                    <a-select-option value="PUT">PUT</a-select-option>
                    <a-select-option value="DELETE">DELETE</a-select-option>
                    <a-select-option value="PATCH">PATCH</a-select-option>
                    <a-select-option value="OPTIONS">OPTIONS</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item label="允许的 HTTP 请求头">
                  <a-select v-model:value="corsFormState.allow_headers" mode="tags" style="width: 100%" placeholder="输入 Header 键并按回车" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="允许携带凭证 (Credentials)">
                  <div style="display: flex; justify-content: space-between; align-items: center">
                    <span>Access-Control-Allow-Credentials 是否设为 true</span>
                    <a-switch v-model:checked="corsFormState.allow_credentials" @change="syncFormToYaml" />
                  </div>
                </a-form-item>
                <a-form-item label="预检缓存最大时间 (Max Age, 秒)">
                  <a-input-number v-model:value="corsFormState.max_age" :min="0" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- GrayRelease -->
              <div v-else-if="configDrawerState.plugin?.name === 'GrayRelease'">
                <a-form-item label="匹配的灰度发布 Header 键">
                  <a-input v-model:value="grayReleaseFormState.header_name" placeholder="例如: X-Beta-User" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- IPRestriction -->
              <div v-else-if="configDrawerState.plugin?.name === 'IPRestriction'">
                <a-form-item label="IP 白名单 (Allow List)">
                  <a-select v-model:value="ipRestrictionFormState.allow_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车，例如: 192.168.1.100 或 10.0.0.0/24" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="IP 黑名单 (Deny List)">
                  <a-select v-model:value="ipRestrictionFormState.deny_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- RateLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'RateLimit'">
                <a-form-item label="限流算法">
                  <a-radio-group v-model:value="rateLimitFormState.algo_type" button-style="solid" @change="syncFormToYaml" style="width: 100%">
                    <a-radio-button value="TokenBucket" style="width: 50%; text-align: center">令牌桶 (TokenBucket)</a-radio-button>
                    <a-radio-button value="SlidingWindow" style="width: 50%; text-align: center">滑动窗口 (SlidingWindow)</a-radio-button>
                  </a-radio-group>
                </a-form-item>
                
                <div v-if="rateLimitFormState.algo_type === 'TokenBucket'" class="dynamic-form-row" style="margin-bottom: 24px">
                  <a-row :gutter="16">
                    <a-col :span="12">
                      <a-form-item label="令牌桶容量">
                        <a-input-number v-model:value="rateLimitFormState.capacity" :min="1" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="12">
                      <a-form-item label="每秒补充速率">
                        <a-input-number v-model:value="rateLimitFormState.refill_rate" :min="1" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                  </a-row>
                </div>
                
                <div v-else class="dynamic-form-row" style="margin-bottom: 24px">
                  <a-row :gutter="16">
                    <a-col :span="12">
                      <a-form-item label="时间窗口时长 (毫秒)">
                        <a-input-number v-model:value="rateLimitFormState.window_ms" :min="1" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="12">
                      <a-form-item label="窗口内最大请求数">
                        <a-input-number v-model:value="rateLimitFormState.max_requests" :min="1" style="width: 100%" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                  </a-row>
                </div>

                <a-form-item label="限流 Key 维度">
                  <a-select v-model:value="rateLimitFormState.key_type" @change="syncFormToYaml" style="width: 100%">
                    <a-select-option value="None">不区分请求方 (全局限流)</a-select-option>
                    <a-select-option value="Ip">按客户端 IP 分别限流</a-select-option>
                    <a-select-option value="Header">按特定请求头值分别限流</a-select-option>
                  </a-select>
                </a-form-item>

                <a-form-item v-if="rateLimitFormState.key_type === 'Header'" label="请求头名称" name="key_header_name" :rules="[{ required: true, message: '请输入请求头名称' }]">
                  <a-input v-model:value="rateLimitFormState.key_header_name" placeholder="例如: X-User-Id" @change="syncFormToYaml" />
                </a-form-item>

                <a-row :gutter="16">
                  <a-col :span="24">
                    <a-form-item label="限流拦截 HTTP 状态码">
                      <a-input-number v-model:value="rateLimitFormState.rejected_status" :min="100" :max="599" style="width: 100%" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                
                <a-form-item label="限流拦截返回响应体 (JSON)">
                  <a-textarea v-model:value="rateLimitFormState.rejected_message" :rows="3" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- Redirect -->
              <div v-else-if="configDrawerState.plugin?.name === 'Redirect'">
                <a-form-item label="重定向状态码 (HTTP Status)">
                  <a-select v-model:value="redirectFormState.status" style="width: 100%" @change="syncFormToYaml">
                    <a-select-option :value="301">301 Moved Permanently</a-select-option>
                    <a-select-option :value="302">302 Found</a-select-option>
                    <a-select-option :value="307">307 Temporary Redirect</a-select-option>
                    <a-select-option :value="308">308 Permanent Redirect</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item label="重定向目标 Location">
                  <a-input v-model:value="redirectFormState.location" placeholder="例如: https://example.com/new-path" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- RemoveRequestHeader / RemoveResponseHeader -->
              <div v-else-if="['RemoveRequestHeader', 'RemoveResponseHeader'].includes(configDrawerState.plugin?.name)">
                <a-form-item label="要删除的 Header 键列表">
                  <a-select v-model:value="removeHeadersFormState.keys" mode="tags" style="width: 100%" placeholder="输入要删除的 Header 键并回车，例如: Authorization" @change="syncFormToYaml" />
                </a-form-item>
              </div>

              <!-- RequestId -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestId'">
                <a-form-item label="注入的 Header 键名">
                  <a-input v-model:value="requestIdFormState.header_name" placeholder="例如: X-Request-ID" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item label="ID 生成算法">
                  <a-select v-model:value="requestIdFormState.algorithm" style="width: 100%" @change="syncFormToYaml">
                    <a-select-option value="uuid">标准 UUID v4 (带横杠)</a-select-option>
                    <a-select-option value="short_uuid">短格式 UUID v4 (无横杠)</a-select-option>
                  </a-select>
                </a-form-item>
              </div>

              <!-- RequestSizeLimit -->
              <div v-else-if="configDrawerState.plugin?.name === 'RequestSizeLimit'">
                <a-form-item label="允许的最大请求体大小 (单位: 字节)">
                  <a-input-number v-model:value="requestSizeLimitFormState.max_size" :min="0" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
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
import { message } from 'ant-design-vue';
import { RedoOutlined, DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import * as jsYaml from 'js-yaml';

const loading = ref(false);
const activeCategory = ref('all');
const rawPluginList = ref<any[]>([]);
const filteredPluginList = ref<any[]>([]);

// 1. 添加/编辑插件表单状态
const pluginDrawerState = ref({
  visible: false,
  isEdit: false,
  editName: ''
});
const pluginFormRef = ref();
const pluginFormState = ref({
  name: '',
  title: '',
  category: 'auth',
  image: '',
  priority: 100,
  description: ''
});

// 2. 策略参数配置表单状态
const configDrawerState = ref<{ visible: boolean; plugin: any | null }>({
  visible: false,
  plugin: null
});
const configFormState = ref({
  enabled: false,
  configYaml: ''
});

const activeTabKey = ref('form');
const isYamlValid = ref(true);

// 各类网关插件的表单响应式状态
const headersFormState = reactive({
  items: [] as { key: string; value: string }[]
});

const apiSignatureFormState = reactive({
  clock_skew_seconds: 300,
  app_secrets: [] as { key: string; value: string }[]
});

const circuitBreakerFormState = reactive({
  failure_rate_threshold: 0.5,
  slow_call_rate_threshold: 0.5,
  slow_call_duration_ms: 1000,
  sliding_window_size: 20,
  minimum_number_of_calls: 10,
  wait_duration_in_open_state: 15,
  probe_timeout_ms: 5000,
  fallback_status: 503,
  fallback_body: ''
});

const corsFormState = reactive({
  allow_origins: [] as string[],
  allow_methods: [] as string[],
  allow_headers: [] as string[],
  allow_credentials: true,
  max_age: 3600
});

const grayReleaseFormState = reactive({
  header_name: 'X-Beta'
});

const ipRestrictionFormState = reactive({
  allow_list: [] as string[],
  deny_list: [] as string[]
});

const rateLimitFormState = reactive({
  algo_type: 'TokenBucket', // 'TokenBucket' | 'SlidingWindow'
  capacity: 100,
  refill_rate: 10,
  window_ms: 1000,
  max_requests: 10,
  key_type: 'None', // 'None' | 'Ip' | 'Header'
  key_header_name: '',
  rejected_status: 429,
  rejected_message: '{"error": "Too Many Requests", "message": "请求过于频繁,请稍后再试"}'
});

const redirectFormState = reactive({
  status: 302,
  location: ''
});

const removeHeadersFormState = reactive({
  keys: [] as string[]
});

const requestIdFormState = reactive({
  header_name: 'X-Request-ID',
  algorithm: 'uuid'
});

const requestSizeLimitFormState = reactive({
  max_size: 1048576
});

const fetchPlugins = async () => {
  loading.value = true;
  try {
    const res = await request.get('/v1/wasm-plugins') as any[];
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

const handleDelete = (name: string) => {
  rawPluginList.value = rawPluginList.value.filter((p) => p.name !== name);
  message.success('卸载插件成功');
  handleCategoryChange();
};

// 1. 增/改 Wasm 插件方法
const showCreateDrawer = () => {
  pluginDrawerState.value.visible = true;
  pluginDrawerState.value.isEdit = false;
  pluginFormState.value = {
    name: '',
    title: '',
    category: 'auth',
    image: '',
    priority: 100,
    description: ''
  };
};

const closePluginDrawer = () => {
  pluginDrawerState.value.visible = false;
};

const handlePluginSubmit = async () => {
  try {
    await pluginFormRef.value.validate();
    
    if (pluginDrawerState.value.isEdit) {
      //
    } else {
      if (rawPluginList.value.some((p) => p.name === pluginFormState.value.name)) {
        message.error('该插件标识已存在');
        return;
      }
      rawPluginList.value.push({
        ...pluginFormState.value,
        enabled: false,
        builtIn: false
      });
      message.success('插件注册并添加成功');
    }
    
    closePluginDrawer();
    handleCategoryChange();
  } catch (err) {
    console.error(err);
  }
};

// 2. 策略参数配置与双向转换机制
const showConfigureDrawer = (plugin: any) => {
  configDrawerState.value.visible = true;
  configDrawerState.value.plugin = plugin;
  configFormState.value.enabled = plugin.enabled;
  
  // 载入默认配置
  let defaultYaml = '';
  if (['AddRequestHeader', 'AddResponseHeader', 'SetRequestHeader', 'SetResponseHeader'].includes(plugin.name)) {
    defaultYaml = `headers:\n  X-Custom-Header: value`;
  } else if (plugin.name === 'ApiSignature') {
    defaultYaml = `clock_skew_seconds: 300\napp_secrets:\n  my_app_key: my_app_secret`;
  } else if (plugin.name === 'CircuitBreaker') {
    defaultYaml = `failure_rate_threshold: 0.5\nslow_call_rate_threshold: 0.5\nslow_call_duration_ms: 1000\nsliding_window_size: 20\nminimum_number_of_calls: 10\nwait_duration_in_open_state: 15\nprobe_timeout_ms: 5000\nfallback_status: 503\nfallback_body: '{"error": "Service Unavailable", "message": "服务熔断降级中,请稍后再试"}'`;
  } else if (plugin.name === 'Cors') {
    defaultYaml = `allow_origins:\n  - '*'\nallow_methods:\n  - GET\n  - POST\nallow_headers:\n  - Content-Type\nallow_credentials: true\nmax_age: 3600`;
  } else if (plugin.name === 'GrayRelease') {
    defaultYaml = `header_name: X-Beta-User`;
  } else if (plugin.name === 'IPRestriction') {
    defaultYaml = `allow_list:\n  - 127.0.0.1\ndeny_list: []`;
  } else if (plugin.name === 'RateLimit') {
    defaultYaml = `algorithm:\n  type: TokenBucket\n  capacity: 100\n  refill_rate: 10\nkey:\n  type: Ip\nrejected_status: 429\nrejected_message: '{"error": "Too Many Requests", "message": "请求过于频繁,请稍后再试"}'`;
  } else if (plugin.name === 'Redirect') {
    defaultYaml = `status: 302\nlocation: https://example.com`;
  } else if (['RemoveRequestHeader', 'RemoveResponseHeader'].includes(plugin.name)) {
    defaultYaml = `keys:\n  - Authorization`;
  } else if (plugin.name === 'RequestId') {
    defaultYaml = `header_name: X-Request-ID\nalgorithm: uuid`;
  } else if (plugin.name === 'RequestSizeLimit') {
    defaultYaml = `max_size: 1048576`;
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
    if (['AddRequestHeader', 'AddResponseHeader', 'SetRequestHeader', 'SetResponseHeader'].includes(pluginName)) {
      headersFormState.items = Object.entries(obj?.headers || {}).map(([k, v]) => ({ key: k, value: String(v) }));
    } else if (pluginName === 'ApiSignature') {
      apiSignatureFormState.clock_skew_seconds = obj?.clock_skew_seconds ?? 300;
      apiSignatureFormState.app_secrets = Object.entries(obj?.app_secrets || {}).map(([k, v]) => ({ key: k, value: String(v) }));
    } else if (pluginName === 'CircuitBreaker') {
      circuitBreakerFormState.failure_rate_threshold = obj?.failure_rate_threshold ?? 0.5;
      circuitBreakerFormState.slow_call_rate_threshold = obj?.slow_call_rate_threshold ?? 0.5;
      circuitBreakerFormState.slow_call_duration_ms = obj?.slow_call_duration_ms ?? 1000;
      circuitBreakerFormState.sliding_window_size = obj?.sliding_window_size ?? 20;
      circuitBreakerFormState.minimum_number_of_calls = obj?.minimum_number_of_calls ?? 10;
      circuitBreakerFormState.wait_duration_in_open_state = obj?.wait_duration_in_open_state ?? 15;
      circuitBreakerFormState.probe_timeout_ms = obj?.probe_timeout_ms ?? 5000;
      circuitBreakerFormState.fallback_status = obj?.fallback_status ?? 503;
      circuitBreakerFormState.fallback_body = obj?.fallback_body ?? '{"error": "Service Unavailable", "message": "服务熔断降级中,请稍后再试"}';
    } else if (pluginName === 'Cors') {
      corsFormState.allow_origins = Array.isArray(obj?.allow_origins) ? obj.allow_origins : (obj?.allow_origins ? [obj.allow_origins] : []);
      corsFormState.allow_methods = Array.isArray(obj?.allow_methods) ? obj.allow_methods : (obj?.allow_methods ? [obj.allow_methods] : []);
      corsFormState.allow_headers = Array.isArray(obj?.allow_headers) ? obj.allow_headers : (obj?.allow_headers ? [obj.allow_headers] : []);
      corsFormState.allow_credentials = obj?.allow_credentials ?? true;
      corsFormState.max_age = obj?.max_age ?? 3600;
    } else if (pluginName === 'GrayRelease') {
      grayReleaseFormState.header_name = obj?.header_name || '';
    } else if (pluginName === 'IPRestriction') {
      ipRestrictionFormState.allow_list = Array.isArray(obj?.allow_list) ? obj.allow_list : [];
      ipRestrictionFormState.deny_list = Array.isArray(obj?.deny_list) ? obj.deny_list : [];
    } else if (pluginName === 'RateLimit') {
      const algo = obj?.algorithm || {};
      rateLimitFormState.algo_type = algo.type || 'TokenBucket';
      rateLimitFormState.capacity = algo.capacity ?? 100;
      rateLimitFormState.refill_rate = algo.refill_rate ?? 10;
      rateLimitFormState.window_ms = algo.window_ms ?? 1000;
      rateLimitFormState.max_requests = algo.max_requests ?? 10;
      
      const keySpec = obj?.key;
      if (!keySpec) {
        rateLimitFormState.key_type = 'None';
        rateLimitFormState.key_header_name = '';
      } else {
        rateLimitFormState.key_type = keySpec.type || 'Ip';
        rateLimitFormState.key_header_name = keySpec.name || '';
      }
      
      rateLimitFormState.rejected_status = obj?.rejected_status ?? 429;
      rateLimitFormState.rejected_message = obj?.rejected_message ?? '{"error": "Too Many Requests", "message": "请求过于频繁,请稍后再试"}';
    } else if (pluginName === 'Redirect') {
      redirectFormState.status = obj?.status ?? 302;
      redirectFormState.location = obj?.location || '';
    } else if (['RemoveRequestHeader', 'RemoveResponseHeader'].includes(pluginName)) {
      removeHeadersFormState.keys = Array.isArray(obj?.keys) ? obj.keys : [];
    } else if (pluginName === 'RequestId') {
      requestIdFormState.header_name = obj?.header_name ?? 'X-Request-ID';
      requestIdFormState.algorithm = obj?.algorithm ?? 'uuid';
    } else if (pluginName === 'RequestSizeLimit') {
      requestSizeLimitFormState.max_size = obj?.max_size ?? 1048576;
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
  if (['AddRequestHeader', 'AddResponseHeader', 'SetRequestHeader', 'SetResponseHeader'].includes(pluginName)) {
    const headersMap: Record<string, string> = {};
    headersFormState.items.forEach(item => {
      if (item.key.trim()) {
        headersMap[item.key.trim()] = item.value;
      }
    });
    obj = { headers: headersMap };
  } else if (pluginName === 'ApiSignature') {
    const secretsMap: Record<string, string> = {};
    apiSignatureFormState.app_secrets.forEach(item => {
      if (item.key.trim()) {
        secretsMap[item.key.trim()] = item.value;
      }
    });
    obj = {
      clock_skew_seconds: apiSignatureFormState.clock_skew_seconds,
      app_secrets: secretsMap
    };
  } else if (pluginName === 'CircuitBreaker') {
    obj = {
      failure_rate_threshold: circuitBreakerFormState.failure_rate_threshold,
      slow_call_rate_threshold: circuitBreakerFormState.slow_call_rate_threshold,
      slow_call_duration_ms: circuitBreakerFormState.slow_call_duration_ms,
      sliding_window_size: circuitBreakerFormState.sliding_window_size,
      minimum_number_of_calls: circuitBreakerFormState.minimum_number_of_calls,
      wait_duration_in_open_state: circuitBreakerFormState.wait_duration_in_open_state,
      probe_timeout_ms: circuitBreakerFormState.probe_timeout_ms,
      fallback_status: circuitBreakerFormState.fallback_status,
      fallback_body: circuitBreakerFormState.fallback_body
    };
  } else if (pluginName === 'Cors') {
    obj = {
      allow_origins: corsFormState.allow_origins,
      allow_methods: corsFormState.allow_methods,
      allow_headers: corsFormState.allow_headers,
      allow_credentials: corsFormState.allow_credentials,
      max_age: corsFormState.max_age
    };
  } else if (pluginName === 'GrayRelease') {
    obj = {
      header_name: grayReleaseFormState.header_name
    };
  } else if (pluginName === 'IPRestriction') {
    obj = {
      allow_list: ipRestrictionFormState.allow_list,
      deny_list: ipRestrictionFormState.deny_list
    };
  } else if (pluginName === 'RateLimit') {
    const algo: any = { type: rateLimitFormState.algo_type };
    if (rateLimitFormState.algo_type === 'TokenBucket') {
      algo.capacity = rateLimitFormState.capacity;
      algo.refill_rate = rateLimitFormState.refill_rate;
    } else {
      algo.window_ms = rateLimitFormState.window_ms;
      algo.max_requests = rateLimitFormState.max_requests;
    }
    
    let keySpec: any = null;
    if (rateLimitFormState.key_type !== 'None') {
      keySpec = { type: rateLimitFormState.key_type };
      if (rateLimitFormState.key_type === 'Header') {
        keySpec.name = rateLimitFormState.key_header_name;
      }
    }
    
    obj = {
      algorithm: algo,
      key: keySpec,
      rejected_status: rateLimitFormState.rejected_status,
      rejected_message: rateLimitFormState.rejected_message
    };
  } else if (pluginName === 'Redirect') {
    obj = {
      status: redirectFormState.status,
      location: redirectFormState.location
    };
  } else if (['RemoveRequestHeader', 'RemoveResponseHeader'].includes(pluginName)) {
    obj = {
      keys: removeHeadersFormState.keys
    };
  } else if (pluginName === 'RequestId') {
    obj = {
      header_name: requestIdFormState.header_name,
      algorithm: requestIdFormState.algorithm
    };
  } else if (pluginName === 'RequestSizeLimit') {
    obj = {
      max_size: requestSizeLimitFormState.max_size
    };
  } else {
    return;
  }
  
  try {
    configFormState.value.configYaml = jsYaml.dump(obj);
  } catch (e) {
    console.error(e);
  }
};

const addHeaderItem = () => {
  headersFormState.items.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeHeaderItem = (index: number) => {
  headersFormState.items.splice(index, 1);
  syncFormToYaml();
};

const addAppSecretItem = () => {
  apiSignatureFormState.app_secrets.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeAppSecretItem = (index: number) => {
  apiSignatureFormState.app_secrets.splice(index, 1);
  syncFormToYaml();
};

const handleConfigSubmit = () => {
  const target = rawPluginList.value.find((p) => p.name === configDrawerState.value.plugin?.name);
  if (target) {
    // 保存前同步一次表单到 YAML
    if (activeTabKey.value === 'form') {
      syncFormToYaml();
    }
    target.enabled = configFormState.value.enabled;
    target.configYaml = configFormState.value.configYaml;
    message.success('配置策略保存成功');
  }
  closeConfigDrawer();
  handleCategoryChange();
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
</style>
