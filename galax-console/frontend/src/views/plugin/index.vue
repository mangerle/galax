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
                <div style="font-weight: bold; margin-bottom: 12px">Header 统一修饰规则列表：</div>
                <div class="factor-table">
                  <a-row class="factor-header" :gutter="8">
                    <a-col :span="6">作用对象</a-col>
                    <a-col :span="6">操作类型</a-col>
                    <a-col :span="5">Header 键</a-col>
                    <a-col :span="5">Header 值</a-col>
                    <a-col :span="2" style="text-align: center">操作</a-col>
                  </a-row>
                  <div v-if="headerRulesFormState.rules.length === 0" class="factor-empty">
                    <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
                  </div>
                  <a-row v-else v-for="(rule, index) in headerRulesFormState.rules" :key="index" class="factor-row" :gutter="8">
                    <a-col :span="6">
                      <a-select v-model:value="rule.target" style="width: 100%" @change="syncFormToYaml">
                        <a-select-option value="request">请求头</a-select-option>
                        <a-select-option value="response">响应头</a-select-option>
                      </a-select>
                    </a-col>
                    <a-col :span="6">
                      <a-select v-model:value="rule.action" style="width: 100%" @change="syncFormToYaml">
                        <a-select-option value="add">追加</a-select-option>
                        <a-select-option value="set">设置</a-select-option>
                        <a-select-option value="remove">删除</a-select-option>
                      </a-select>
                    </a-col>
                    <a-col :span="5">
                      <a-input v-model:value="rule.name" placeholder="键名" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="5">
                      <a-input v-model:value="rule.value" placeholder="值 (Remove时无效)" :disabled="rule.action === 'remove'" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="2" style="text-align: center">
                      <a-button type="link" danger @click="removeHeaderRule(index)" style="padding: 0">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <div style="margin-top: 8px">
                  <span class="add-param-btn" @click="addHeaderRule">
                    <PlusOutlined style="margin-right: 4px" />添加修饰规则
                  </span>
                </div>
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
                <div v-for="(item, index) in mockFormState.headers" :key="index" class="dynamic-form-row">
                  <a-row :gutter="12" style="align-items: center; margin-bottom: 12px">
                    <a-col :span="10">
                      <a-form-item label="Header 键" style="margin-bottom: 0">
                        <a-input v-model:value="item.key" placeholder="例如: X-Mock" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="11">
                      <a-form-item label="Header 值" style="margin-bottom: 0">
                        <a-input v-model:value="item.value" placeholder="例如: true" @change="syncFormToYaml" />
                      </a-form-item>
                    </a-col>
                    <a-col :span="3" style="text-align: center; padding-top: 24px">
                      <a-button danger type="link" @click="removeMockHeader(index)">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <a-button type="dashed" block @click="addMockHeader" style="margin-top: 8px">
                  <template #icon><PlusOutlined /></template>
                  添加响应头
                </a-button>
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

              <!-- Jwt -->
              <div v-else-if="configDrawerState.plugin?.name === 'Jwt'">
                <a-form-item label="签名算法">
                  <a-select v-model:value="jwtFormState.algorithm" style="width: 100%" @change="syncFormToYaml">
                    <a-select-option value="HS256">HS256 (HMAC + SHA256, 对称)</a-select-option>
                    <a-select-option value="HS384">HS384 (HMAC + SHA384, 对称)</a-select-option>
                    <a-select-option value="HS512">HS512 (HMAC + SHA512, 对称)</a-select-option>
                    <a-select-option value="RS256">RS256 (RSA + SHA256, 非对称)</a-select-option>
                    <a-select-option value="RS384">RS384 (RSA + SHA384, 非对称)</a-select-option>
                    <a-select-option value="RS512">RS512 (RSA + SHA512, 非对称)</a-select-option>
                    <a-select-option value="ES256">ES256 (ECDSA P-256, 非对称)</a-select-option>
                    <a-select-option value="ES384">ES384 (ECDSA P-384, 非对称)</a-select-option>
                    <a-select-option value="PS256">PS256 (RSASSA-PSS + SHA256)</a-select-option>
                    <a-select-option value="PS384">PS384 (RSASSA-PSS + SHA384)</a-select-option>
                    <a-select-option value="PS512">PS512 (RSASSA-PSS + SHA512)</a-select-option>
                    <a-select-option value="EdDSA">EdDSA (Ed25519, 非对称)</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item v-if="jwtFormState.algorithm.startsWith('HS')" label="HMAC 共享密钥 (secret)">
                  <a-input-password v-model:value="jwtFormState.secret" placeholder="例如: your-shared-secret" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item v-else label="公钥 (PEM 格式)" tooltip="RS*/ES*/PS*/EdDSA 系列算法需配置 PEM 格式公钥">
                  <a-textarea v-model:value="jwtFormState.public_key" :rows="4" placeholder="-----BEGIN PUBLIC KEY-----&#10;...&#10;-----END PUBLIC KEY-----" style="font-family: monospace; font-size: 12px" @change="syncFormToYaml" />
                </a-form-item>
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="Token 请求头名">
                      <a-input v-model:value="jwtFormState.header_name" placeholder="例如: Authorization" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="Token 前缀">
                      <a-input v-model:value="jwtFormState.token_prefix" placeholder="例如: Bearer " @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-form-item label="启用 Query 参数取值" tooltip="开启后,当请求头缺失时从 query 参数取 token">
                  <a-switch v-model:checked="jwtFormState.enable_query" @change="syncFormToYaml" />
                </a-form-item>
                <a-form-item v-if="jwtFormState.enable_query" label="Query 参数名">
                  <a-input v-model:value="jwtFormState.query_name" placeholder="例如: token" @change="syncFormToYaml" />
                </a-form-item>
                <a-row :gutter="16">
                  <a-col :span="12">
                    <a-form-item label="签发者 (iss)" tooltip="配置则校验 iss 声明,留空不校验">
                      <a-input v-model:value="jwtFormState.issuer" placeholder="可选" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                  <a-col :span="12">
                    <a-form-item label="受众 (aud)" tooltip="配置则校验 aud 声明,留空不校验">
                      <a-input v-model:value="jwtFormState.audience" placeholder="可选" @change="syncFormToYaml" />
                    </a-form-item>
                  </a-col>
                </a-row>
                <a-form-item label="时钟偏差容忍 (秒)" tooltip="exp/nbf 校验的时钟偏差容忍秒数">
                  <a-input-number v-model:value="jwtFormState.leeway_seconds" :min="0" style="width: 100%" @change="syncFormToYaml" />
                </a-form-item>
                <div style="font-weight: bold; margin-bottom: 12px">注入下游的 Claims：</div>
                <div class="factor-table">
                  <a-row class="factor-header" :gutter="8">
                    <a-col :span="10">Claim 名</a-col>
                    <a-col :span="11">下游 Header 名</a-col>
                    <a-col :span="3" style="text-align: center">操作</a-col>
                  </a-row>
                  <div v-if="jwtFormState.inject_claims.length === 0" class="factor-empty">
                    <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
                  </div>
                  <a-row v-else v-for="(item, index) in jwtFormState.inject_claims" :key="index" class="factor-row" :gutter="8">
                    <a-col :span="10">
                      <a-input v-model:value="item.key" placeholder="例如: sub" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="11">
                      <a-input v-model:value="item.value" placeholder="例如: X-Consumer" @change="syncFormToYaml" />
                    </a-col>
                    <a-col :span="3" style="text-align: center">
                      <a-button type="link" danger @click="removeJwtClaim(index)" style="padding: 0">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <div style="margin-top: 8px">
                  <span class="add-param-btn" @click="addJwtClaim">
                    <PlusOutlined style="margin-right: 4px" />添加 Claim 映射
                  </span>
                </div>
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



const requestIdFormState = reactive({
  header_name: 'X-Request-ID',
  algorithm: 'uuid'
});

const requestSizeLimitFormState = reactive({
  max_size: 1048576
});

const headerRulesFormState = reactive({
  rules: [] as { action: string; target: string; name: string; value?: string }[]
});

const jwtFormState = reactive({
  algorithm: 'HS256',
  secret: '',
  public_key: '',
  header_name: 'Authorization',
  token_prefix: 'Bearer ',
  query_name: '',
  enable_query: false,
  issuer: '',
  audience: '',
  leeway_seconds: 60,
  inject_claims: [] as { key: string; value: string }[]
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
    defaultYaml = `rules:\n  - action: add\n    target: request\n    name: X-Custom-Header\n    value: value`;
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
  } else if (plugin.name === 'Mock') {
    defaultYaml = `status: 200\nbody: '{"code":0,"msg":"ok"}'\ncontent_type: application/json`;
  } else if (plugin.name === 'RequestId') {
    defaultYaml = `header_name: X-Request-ID\nalgorithm: uuid`;
  } else if (plugin.name === 'RequestSizeLimit') {
    defaultYaml = `max_size: 1048576`;
  } else if (plugin.name === 'Jwt') {
    defaultYaml = `algorithm: HS256\nsecret: your-shared-secret\nheader_name: Authorization\ntoken_prefix: 'Bearer '\nleeway_seconds: 60\ninject_claims:\n  sub: X-Consumer`;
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
    if (pluginName === 'Header') {
      headerRulesFormState.rules = Array.isArray(obj?.rules) ? obj.rules.map((r: any) => ({
        action: r.action || 'add',
        target: r.target || 'request',
        name: r.name || '',
        value: r.value !== undefined ? String(r.value) : undefined
      })) : [];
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
    } else if (pluginName === 'Mock') {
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
    } else if (pluginName === 'RequestId') {
      requestIdFormState.header_name = obj?.header_name ?? 'X-Request-ID';
      requestIdFormState.algorithm = obj?.algorithm ?? 'uuid';
    } else if (pluginName === 'RequestSizeLimit') {
      requestSizeLimitFormState.max_size = obj?.max_size ?? 1048576;
    } else if (pluginName === 'Jwt') {
      jwtFormState.algorithm = obj?.algorithm ?? 'HS256';
      jwtFormState.secret = obj?.secret ?? '';
      jwtFormState.public_key = obj?.public_key ?? '';
      jwtFormState.header_name = obj?.header_name ?? 'Authorization';
      jwtFormState.token_prefix = obj?.token_prefix ?? 'Bearer ';
      jwtFormState.query_name = obj?.query_name ?? '';
      jwtFormState.enable_query = !!obj?.query_name;
      jwtFormState.issuer = obj?.issuer ?? '';
      jwtFormState.audience = obj?.audience ?? '';
      jwtFormState.leeway_seconds = obj?.leeway_seconds ?? 60;
      jwtFormState.inject_claims = Object.entries(obj?.inject_claims || {}).map(([k, v]) => ({ key: k, value: String(v) }));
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
  if (pluginName === 'Header') {
    obj = {
      rules: headerRulesFormState.rules.map(rule => {
        const item: any = {
          action: rule.action,
          target: rule.target,
          name: rule.name.trim()
        };
        if (rule.action !== 'remove' && rule.value !== undefined) {
          item.value = rule.value;
        }
        return item;
      })
    };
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
  } else if (pluginName === 'Mock') {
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
  } else if (pluginName === 'RequestId') {
    obj = {
      header_name: requestIdFormState.header_name,
      algorithm: requestIdFormState.algorithm
    };
  } else if (pluginName === 'RequestSizeLimit') {
    obj = {
      max_size: requestSizeLimitFormState.max_size
    };
  } else if (pluginName === 'Jwt') {
    obj = {
      algorithm: jwtFormState.algorithm,
      header_name: jwtFormState.header_name,
      token_prefix: jwtFormState.token_prefix,
      leeway_seconds: jwtFormState.leeway_seconds
    };
    if (jwtFormState.algorithm.startsWith('HS')) {
      if (jwtFormState.secret) obj.secret = jwtFormState.secret;
    } else {
      if (jwtFormState.public_key) obj.public_key = jwtFormState.public_key;
    }
    if (jwtFormState.enable_query && jwtFormState.query_name) {
      obj.query_name = jwtFormState.query_name;
    }
    if (jwtFormState.issuer) obj.issuer = jwtFormState.issuer;
    if (jwtFormState.audience) obj.audience = jwtFormState.audience;
    const claimsMap: Record<string, string> = {};
    jwtFormState.inject_claims.forEach(item => {
      if (item.key.trim()) {
        claimsMap[item.key.trim()] = item.value;
      }
    });
    if (Object.keys(claimsMap).length > 0) {
      obj.inject_claims = claimsMap;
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


const addHeaderRule = () => {
  headerRulesFormState.rules.push({ action: 'add', target: 'request', name: '', value: '' });
  syncFormToYaml();
};

const removeHeaderRule = (index: number) => {
  headerRulesFormState.rules.splice(index, 1);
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

const addMockHeader = () => {
  mockFormState.headers.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeMockHeader = (index: number) => {
  mockFormState.headers.splice(index, 1);
  syncFormToYaml();
};

const addJwtClaim = () => {
  jwtFormState.inject_claims.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeJwtClaim = (index: number) => {
  jwtFormState.inject_claims.splice(index, 1);
  syncFormToYaml();
};

const handleConfigSubmit = async () => {
  try {
    if (activeTabKey.value === 'form') {
      syncFormToYaml();
    }

    const payload = {
      enabled: configFormState.value.enabled,
      configYaml: configFormState.value.configYaml,
      priority: configFormState.value.priority
    };

    await request.put(`/global-plugins/${configDrawerState.value.plugin.name}`, payload);
    message.success('全局策略配置保存成功');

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
