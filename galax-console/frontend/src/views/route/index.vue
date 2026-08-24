<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">路由配置</h3>
    
    <!-- 头部搜索过滤表单 (两端对齐对称卡片布局) -->
    <div class="search-form-container">
      <a-form :model="filterState" layout="inline" style="flex: 1">
        <a-form-item label="路由名称">
          <a-select
            v-model:value="filterState.names"
            mode="multiple"
            placeholder="请选择路由"
            allow-clear
            style="width: 200px"
            :options="nameOptions"
          />
        </a-form-item>
        <a-form-item label="关联域名">
          <a-select
            v-model:value="filterState.domains"
            mode="multiple"
            placeholder="请选择域名"
            allow-clear
            style="width: 200px"
            :options="domainOptions"
          />
        </a-form-item>
        <a-form-item label="目标服务">
          <a-select
            v-model:value="filterState.services"
            mode="multiple"
            placeholder="请选择服务"
            allow-clear
            style="width: 200px"
            :options="serviceOptions"
          />
        </a-form-item>
      </a-form>
      <div class="search-actions">
        <a-space>
          <a-button type="primary" @click="handleSearch">筛选</a-button>
          <a-button @click="handleReset">重置</a-button>
          <a-button type="primary" @click="showCreateDrawer">创建路由</a-button>
          <a-button @click="fetchRoutes">
            <template #icon><RedoOutlined /></template>
          </a-button>
        </a-space>
      </div>
    </div>

    <!-- 路由展示表格 -->
    <a-table
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      :pagination="false"
      row-key="name"
      v-model:expandedRowKeys="expandedRowKeys"
      bordered
      @expand="handleExpand"
    >
      <template #expandedRowRender="{ record }">
        <div style="padding: 8px 16px; background: #fafafa">
          <h5 style="margin-bottom: 12px; font-weight: bold">已启用插件：</h5>
          <a-table
            :dataSource="getEnabledPlugins(record)"
            :columns="pluginColumns"
            :pagination="false"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record: pluginRecord }">
              <template v-if="column.key === 'action'">
                <a-button type="link" size="small" @click="handleEditPlugin(record, pluginRecord)">配置</a-button>
              </template>
            </template>
            <template #emptyText>
              <span style="color: rgba(0, 0, 0, 0.45)">该路由暂未开启任何插件</span>
            </template>
          </a-table>
        </div>
      </template>
      
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'order'">
          <a-tag color="orange">{{ record.order ?? 0 }}</a-tag>
        </template>
        <template v-else-if="column.key === 'domains'">
          <span>{{ record.domains?.join(', ') || '-' }}</span>
        </template>
        <template v-else-if="column.key === 'paths'">
          <template v-if="record.paths && record.paths.length">
            <a-space size="small" wrap>
              <a-tag v-for="path in record.paths" :key="path" color="blue">{{ path }}</a-tag>
            </a-space>
          </template>
          <template v-else>
            <span>-</span>
          </template>
        </template>
        <template v-else-if="column.key === 'methods'">
          <template v-if="record.methods && record.methods.length">
            <a-space size="small" wrap>
              <a-tag v-for="method in record.methods" :key="method" color="purple">{{ method }}</a-tag>
            </a-space>
          </template>
          <template v-else>
            <a-tag color="default">ALL</a-tag>
          </template>
        </template>
        <template v-else-if="column.key === 'queries'">
          <template v-if="record.queries && record.queries.length">
            <a-space size="small" wrap>
              <a-tag v-for="(q, idx) in record.queries" :key="idx" color="cyan">
                {{ q.key }} ({{ q.matchType }}): {{ q.matchValue }}
              </a-tag>
            </a-space>
          </template>
          <template v-else>
            <span>-</span>
          </template>
        </template>
        <template v-else-if="column.key === 'services'">
          <a-tag :color="record.tls ? 'purple' : 'blue'" style="margin-right: 4px">
            {{ (record.scheme || 'http').toUpperCase() }}{{ record.tls ? ' (TLS)' : ' (明文)' }}
          </a-tag>
          <span v-if="record.upstreamType === 'lb'">
            <a-tag color="cyan">负载均衡</a-tag> {{ record.serviceName }}
          </span>
          <span v-else-if="record.upstreamType === 'direct'">
            <a-tag color="orange">静态直连</a-tag> {{ record.directHost }}
          </span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-button type="link" size="small" @click="showRoutePluginDrawer(record)">插件</a-button>
            <a-popconfirm
              title="确定删除此路由吗？"
              ok-text="确认"
              cancel-text="取消"
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 路由级插件配置抽屉 -->
    <a-drawer
      :title="`路由插件配置：${routePluginDrawer.routeName}`"
      placement="right"
      width="700"
      :open="routePluginDrawer.visible"
      @close="closeRoutePluginDrawer"
    >
      <a-spin :spinning="routePluginDrawer.loading">
        <!-- 分类过滤 -->
        <a-radio-group v-model:value="routePluginDrawer.activeCategory" button-style="solid" style="margin-bottom: 20px" @change="filterRoutePlugins">
          <a-radio-button value="all">全部</a-radio-button>
          <a-radio-button value="auth">认证授权</a-radio-button>
          <a-radio-button value="security">安全防护</a-radio-button>
          <a-radio-button value="traffic">流量控制</a-radio-button>
        </a-radio-group>

        <a-row :gutter="[16, 16]">
          <a-col v-for="plugin in routePluginDrawer.filteredPlugins" :key="plugin.name" :span="12">
            <a-card hoverable size="small" style="height: 100%">
              <a-card-meta :title="plugin.title">
                <template #description>
                  <div style="font-size: 12px; color: rgba(0,0,0,0.45); margin-bottom: 8px; height: 36px; overflow: hidden;">{{ plugin.description }}</div>
                </template>
              </a-card-meta>
              <div style="display: flex; justify-content: space-between; align-items: center; margin-top: 12px">
                <a-tag :color="plugin.enabled ? 'green' : 'default'">{{ plugin.enabled ? '已启用' : '未启用' }}</a-tag>
                <a-button type="link" size="small" @click="showRoutePluginConfigDrawer(plugin)">配置</a-button>
              </div>
            </a-card>
          </a-col>
        </a-row>
      </a-spin>
    </a-drawer>

    <!-- 路由级单个插件配置抽屉 -->
    <a-drawer
      :title="`配置插件：${routePluginConfigDrawer.plugin?.title || ''}`"
      placement="right"
      width="640"
      :open="routePluginConfigDrawer.visible"
      @close="closeRoutePluginConfigDrawer"
    >
      <div v-if="routePluginConfigDrawer.plugin" style="margin-bottom: 16px">
        <p style="color: rgba(0,0,0,0.45)">{{ routePluginConfigDrawer.plugin.description }}</p>
      </div>
      <a-form layout="vertical" v-if="routePluginConfigDrawer.plugin">
        <!-- 启用状态 -->
        <a-form-item label="插件启用状态">
          <div style="display: flex; justify-content: space-between; align-items: center">
            <span>是否为该路由启用此策略插件</span>
            <a-switch v-model:checked="routePluginConfigDrawer.enabled" />
          </div>
        </a-form-item>

        <!-- 执行优先级 -->
        <a-form-item label="执行优先级 (order)" tooltip="数值越小越优先执行，默认路由级插件为 0">
          <a-input-number v-model:value="routePluginConfigDrawer.priority" style="width: 100%" />
        </a-form-item>

        <!-- 表单/YAML 双模式页签 -->
        <a-tabs v-model:activeKey="routePluginConfigDrawer.activeTabKey" @change="handleRoutePluginTabChange" style="margin-top: 8px">
          <!-- 表单配置页签 -->
          <a-tab-pane key="form" tab="表单配置">
            <div v-if="!routePluginConfigDrawer.isYamlValid" style="margin-bottom: 16px">
              <a-alert message="检测到当前 YAML 语法存在错误，请先切回 YAML配置 页签进行格式修复以生成表单。" type="warning" show-icon />
            </div>
            <div v-else style="padding-top: 8px">
              <!-- Header 统一修饰规则列表 -->
              <div v-if="routePluginConfigDrawer.plugin?.name === 'Header'">
                <div style="font-weight: bold; margin-bottom: 12px">Header 统一修饰规则列表：</div>
                <div class="factor-table">
                  <a-row class="factor-header" :gutter="8">
                    <a-col :span="6">作用对象</a-col>
                    <a-col :span="6">操作类型</a-col>
                    <a-col :span="5">Header 键</a-col>
                    <a-col :span="5">Header 值</a-col>
                    <a-col :span="2" style="text-align: center">操作</a-col>
                  </a-row>
                  <a-row v-for="(rule, index) in rpcHeaderRulesFormState.rules" :key="index" class="factor-row" :gutter="8">
                    <a-col :span="6">
                      <a-select v-model:value="rule.target" style="width: 100%" @change="syncRpcFormToYaml">
                        <a-select-option value="request">请求头</a-select-option>
                        <a-select-option value="response">响应头</a-select-option>
                      </a-select>
                    </a-col>
                    <a-col :span="6">
                      <a-select v-model:value="rule.action" style="width: 100%" @change="syncRpcFormToYaml">
                        <a-select-option value="add">追加</a-select-option>
                        <a-select-option value="set">设置</a-select-option>
                        <a-select-option value="remove">删除</a-select-option>
                      </a-select>
                    </a-col>
                    <a-col :span="5">
                      <a-input v-model:value="rule.name" placeholder="键名" @change="syncRpcFormToYaml" />
                    </a-col>
                    <a-col :span="5">
                      <a-input v-model:value="rule.value" placeholder="值 (Remove时无效)" :disabled="rule.action === 'remove'" @change="syncRpcFormToYaml" />
                    </a-col>
                    <a-col :span="2" style="text-align: center">
                      <a-button type="link" danger @click="removeRpcHeaderRule(index)" style="padding: 0">
                        <template #icon><DeleteOutlined /></template>
                      </a-button>
                    </a-col>
                  </a-row>
                </div>
                <div style="margin-top: 8px">
                  <span class="add-param-btn" @click="addRpcHeaderRule">
                    <PlusOutlined style="margin-right: 4px" />添加修饰规则
                  </span>
                </div>
              </div>

              <!-- ApiSignature -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'ApiSignature'">
                <a-form-item label="允许的时钟偏差 (单位: 秒)">
                  <a-input-number v-model:value="rpcApiSigFormState.clock_skew_seconds" :min="0" style="width: 100%" @change="syncRpcFormToYaml" />
                </a-form-item>
                <div style="font-weight: bold; margin-bottom: 12px">App Key 与 Secret 映射：</div>
                <div v-for="(item, index) in rpcApiSigFormState.app_secrets" :key="index">
                  <a-row :gutter="12" style="align-items: center; margin-bottom: 12px">
                    <a-col :span="10"><a-form-item label="App Key" style="margin-bottom: 0"><a-input v-model:value="item.key" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                    <a-col :span="11"><a-form-item label="Secret" style="margin-bottom: 0"><a-input v-model:value="item.value" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                    <a-col :span="3" style="text-align: center; padding-top: 24px"><a-button danger type="link" @click="rpcApiSigFormState.app_secrets.splice(index, 1); syncRpcFormToYaml()"><template #icon><DeleteOutlined /></template></a-button></a-col>
                  </a-row>
                </div>
                <a-button type="dashed" block @click="rpcApiSigFormState.app_secrets.push({ key: '', value: '' }); syncRpcFormToYaml()"><template #icon><PlusOutlined /></template>添加秘钥项</a-button>
              </div>

              <!-- CircuitBreaker -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'CircuitBreaker'">
                <a-row :gutter="16">
                  <a-col :span="12"><a-form-item label="失败率触发阈值 (0~1)"><a-input-number v-model:value="rpcCbFormState.failure_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                  <a-col :span="12"><a-form-item label="慢调用率触发阈值 (0~1)"><a-input-number v-model:value="rpcCbFormState.slow_call_rate_threshold" :min="0" :max="1" :step="0.1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                </a-row>
                <a-row :gutter="16">
                  <a-col :span="12"><a-form-item label="慢调用判定时间 (毫秒)"><a-input-number v-model:value="rpcCbFormState.slow_call_duration_ms" :min="0" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                  <a-col :span="12"><a-form-item label="滑动窗口记录大小"><a-input-number v-model:value="rpcCbFormState.sliding_window_size" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                </a-row>
                <a-row :gutter="16">
                  <a-col :span="12"><a-form-item label="最小触发熔断调用次数"><a-input-number v-model:value="rpcCbFormState.minimum_number_of_calls" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                  <a-col :span="12"><a-form-item label="熔断等待恢复时长 (秒)"><a-input-number v-model:value="rpcCbFormState.wait_duration_in_open_state" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                </a-row>
                <a-form-item label="降级 HTTP 状态码"><a-input-number v-model:value="rpcCbFormState.fallback_status" :min="100" :max="599" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="降级返回响应体 (JSON)"><a-textarea v-model:value="rpcCbFormState.fallback_body" :rows="3" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- Cors -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'Cors'">
                <a-form-item label="允许的 Origin"><a-select v-model:value="rpcCorsFormState.allow_origins" mode="tags" style="width: 100%" placeholder="输入域名并按回车" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="允许的 HTTP 方法">
                  <a-select v-model:value="rpcCorsFormState.allow_methods" mode="multiple" style="width: 100%" @change="syncRpcFormToYaml">
                    <a-select-option value="GET">GET</a-select-option>
                    <a-select-option value="POST">POST</a-select-option>
                    <a-select-option value="PUT">PUT</a-select-option>
                    <a-select-option value="DELETE">DELETE</a-select-option>
                    <a-select-option value="PATCH">PATCH</a-select-option>
                    <a-select-option value="OPTIONS">OPTIONS</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item label="允许的请求头"><a-select v-model:value="rpcCorsFormState.allow_headers" mode="tags" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="允许携带凭证">
                  <div style="display: flex; justify-content: space-between; align-items: center">
                    <span>Access-Control-Allow-Credentials</span>
                    <a-switch v-model:checked="rpcCorsFormState.allow_credentials" @change="syncRpcFormToYaml" />
                  </div>
                </a-form-item>
                <a-form-item label="预检缓存时间 (秒)"><a-input-number v-model:value="rpcCorsFormState.max_age" :min="0" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- GrayRelease -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'GrayRelease'">
                <a-form-item label="匹配的灰度发布 Header 键"><a-input v-model:value="rpcGrayFormState.header_name" placeholder="例如: X-Beta-User" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- IPRestriction -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'IPRestriction'">
                <a-form-item label="IP 白名单"><a-select v-model:value="rpcIpFormState.allow_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并回车" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="IP 黑名单"><a-select v-model:value="rpcIpFormState.deny_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并回车" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- RateLimit -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'RateLimit'">
                <a-form-item label="限流算法">
                  <a-radio-group v-model:value="rpcRateLimitFormState.algo_type" button-style="solid" style="width: 100%" @change="syncRpcFormToYaml">
                    <a-radio-button value="TokenBucket" style="width: 50%; text-align: center">令牌桶 (TokenBucket)</a-radio-button>
                    <a-radio-button value="SlidingWindow" style="width: 50%; text-align: center">滑动窗口 (SlidingWindow)</a-radio-button>
                  </a-radio-group>
                </a-form-item>
                <a-row :gutter="16" v-if="rpcRateLimitFormState.algo_type === 'TokenBucket'">
                  <a-col :span="12"><a-form-item label="令牌桶容量"><a-input-number v-model:value="rpcRateLimitFormState.capacity" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                  <a-col :span="12"><a-form-item label="每秒补充速率"><a-input-number v-model:value="rpcRateLimitFormState.refill_rate" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                </a-row>
                <a-row :gutter="16" v-else>
                  <a-col :span="12"><a-form-item label="时间窗口 (毫秒)"><a-input-number v-model:value="rpcRateLimitFormState.window_ms" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                  <a-col :span="12"><a-form-item label="窗口内最大请求数"><a-input-number v-model:value="rpcRateLimitFormState.max_requests" :min="1" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item></a-col>
                </a-row>
                <a-form-item label="限流 Key 维度">
                  <a-select v-model:value="rpcRateLimitFormState.key_type" style="width: 100%" @change="syncRpcFormToYaml">
                    <a-select-option value="None">不区分请求方 (全局限流)</a-select-option>
                    <a-select-option value="Ip">按客户端 IP 分别限流</a-select-option>
                    <a-select-option value="Header">按特定请求头值分别限流</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item v-if="rpcRateLimitFormState.key_type === 'Header'" label="请求头名称"><a-input v-model:value="rpcRateLimitFormState.key_header_name" placeholder="例如: X-User-Id" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="限流拦截 HTTP 状态码"><a-input-number v-model:value="rpcRateLimitFormState.rejected_status" :min="100" :max="599" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="限流拦截返回响应体 (JSON)"><a-textarea v-model:value="rpcRateLimitFormState.rejected_message" :rows="3" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- Redirect -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'Redirect'">
                <a-form-item label="重定向状态码">
                  <a-select v-model:value="rpcRedirectFormState.status" style="width: 100%" @change="syncRpcFormToYaml">
                    <a-select-option :value="301">301 Moved Permanently</a-select-option>
                    <a-select-option :value="302">302 Found</a-select-option>
                    <a-select-option :value="307">307 Temporary Redirect</a-select-option>
                    <a-select-option :value="308">308 Permanent Redirect</a-select-option>
                  </a-select>
                </a-form-item>
                <a-form-item label="重定向目标 Location"><a-input v-model:value="rpcRedirectFormState.location" placeholder="例如: https://example.com/new-path" @change="syncRpcFormToYaml" /></a-form-item>
              </div>



              <!-- RequestId -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'RequestId'">
                <a-form-item label="注入的 Header 键名"><a-input v-model:value="rpcRequestIdFormState.header_name" placeholder="例如: X-Request-ID" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="ID 生成算法">
                  <a-select v-model:value="rpcRequestIdFormState.algorithm" style="width: 100%" @change="syncRpcFormToYaml">
                    <a-select-option value="uuid">标准 UUID v4 (带横杠)</a-select-option>
                    <a-select-option value="short_uuid">短格式 UUID v4 (无横杠)</a-select-option>
                  </a-select>
                </a-form-item>
              </div>

              <!-- BodySizeLimit -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'BodySizeLimit'">
                <a-form-item label="请求体最大大小 (字节)"><a-input-number v-model:value="rpcSizeLimitFormState.max_request_size" :min="0" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
                <a-form-item label="响应体最大大小 (字节)"><a-input-number v-model:value="rpcSizeLimitFormState.max_response_size" :min="0" style="width: 100%" @change="syncRpcFormToYaml" /></a-form-item>
              </div>

              <!-- FaultInjection -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'FaultInjection'">
                <FaultInjectionForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- TrafficColoration -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'TrafficColoration'">
                <TrafficColorationForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- CanarySplit -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'CanarySplit'">
                <CanarySplitForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- Mock -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'Mock'">
                <MockForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- Jwt -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'Jwt'">
                <JwtForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- ApiKey -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'ApiKey'">
                <ApiKeyForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- BasicAuth -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'BasicAuth'">
                <BasicAuthForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- TrafficMirror -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'TrafficMirror'">
                <TrafficMirrorForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- RequestValidator -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'RequestValidator'">
                <RequestValidatorForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- WafLite -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'WafLite'">
                <WafLiteForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- ResponseCache -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'ResponseCache'">
                <ResponseCacheForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- Compression -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'Compression'">
                <CompressionForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- RequestTransform -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'RequestTransform'">
                <RequestTransformForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- ResponseTransform -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'ResponseTransform'">
                <ResponseTransformForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- TimeBasedAccess -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'TimeBasedAccess'">
                <TimeBasedAccessForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- DebugHeaders -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'DebugHeaders'">
                <DebugHeadersForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- ConcurrencyLimit -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'ConcurrencyLimit'">
                <ConcurrencyLimitForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- RequestDecompression -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'RequestDecompression'">
                <RequestDecompressionForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- AdaptiveConcurrency -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'AdaptiveConcurrency'">
                <AdaptiveConcurrencyForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- TrafficLane -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'TrafficLane'">
                <TrafficLaneForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- GrpcGovernance -->
              <div v-else-if="routePluginConfigDrawer.plugin?.name === 'GrpcGovernance'">
                <GrpcGovernanceForm v-model="routePluginConfigDrawer.configYaml" />
              </div>

              <!-- 通用兜底 -->
              <div v-else>
                <a-empty description="该插件未定义表单 Schema，请使用 YAML 配置" />
              </div>











            </div>
          </a-tab-pane>

          <!-- YAML 配置页签 -->
          <a-tab-pane key="yaml" tab="YAML 配置">
            <a-form-item label="YAML 参数">
              <a-textarea
                v-model:value="routePluginConfigDrawer.configYaml"
                :rows="14"
                style="font-family: monospace; font-size: 13px"
                placeholder="# 请输入 YAML 配置"
                @blur="handleRpcYamlBlur"
              />
            </a-form-item>
          </a-tab-pane>
        </a-tabs>
      </a-form>
      <template #extra>
        <a-space>
          <a-button @click="closeRoutePluginConfigDrawer">取消</a-button>
          <a-button type="primary" :loading="routePluginConfigDrawer.saving" @click="handleRoutePluginConfigSubmit">保存配置</a-button>
        </a-space>
      </template>
    </a-drawer>


    <!-- 创建/编辑路由的抽屉表单 -->
    <a-drawer
      :title="drawerState.isEdit ? '编辑路由' : '创建路由'"
      placement="right"
      width="640"
      :open="drawerState.visible"
      @close="closeDrawer"
    >
      <a-form :model="formState" layout="vertical" ref="formRef">
        <!-- 路由名称 -->
        <a-form-item
          name="name"
          label="路由名称"
          tooltip="英文、数字、中划线组成，且不能以中划线开头 or 结尾，长度在 63 个字符以内"
          :rules="[
            { required: true, message: '请输入路由名称' },
            { pattern: /^[a-z0-9][a-z0-9.-]*$/, message: '仅支持小写英文、数字和中划线' }
          ]"
        >
          <a-input v-model:value="formState.name" placeholder="请输入路由名称，如 custom-api" :disabled="drawerState.isEdit" />
        </a-form-item>

        <!-- 匹配优先级 (Order) -->
        <a-form-item
          name="order"
          label="匹配优先级 (Order)"
          tooltip="数值越小越优先匹配。默认值为 0，可配置负数或正数（如 -10 优先于 0 优先于 10）"
        >
          <a-input-number v-model:value="formState.order" style="width: 100%" placeholder="请输入优先级数值，默认 0，数值越小越优先" />
        </a-form-item>

        <!-- 关联域名 -->
        <a-form-item
          name="domains"
          label="关联域名"
        >
          <a-select
            v-model:value="formState.domains"
            mode="tags"
            placeholder="请选择或手动输入关联域名，留空表示关联所有域名"
            style="width: 100%"
            :options="domainListOptions"
          />
          <!-- 非平凡 Host 正则/前缀(YAML 手写路由):无法在 domains 中编辑,
               作为不透明字段往返保留——丢弃会让路由的 Host 限制被静默删除 -->
          <a-alert
            v-if="formState.hostMatcher"
            type="warning"
            show-icon
            style="margin-top: 8px"
            :message="hostMatcherDescription"
          />
        </a-form-item>

        <!-- 路径匹配配置 (支持多路径，无匹配类型选择，支持动态增减) -->
        <a-form-item label="匹配路径 (支持多路径 OR 匹配)" required>
          <div v-for="(_, index) in formState.paths" :key="index" style="display: flex; gap: 8px; align-items: center; margin-bottom: 8px">
            <a-input v-model:value="formState.paths[index]" placeholder="以 / 开头，支持通配符，如 /api/** 或 /user" style="flex: 1" />
            <a-button type="link" danger @click="removePath(index)" :disabled="formState.paths.length === 1" style="padding: 0">
              <template #icon><DeleteOutlined /></template>
            </a-button>
          </div>
          <div>
            <span class="add-param-btn" @click="addPath">
              <PlusOutlined style="margin-right: 4px" />路径
            </span>
          </div>
        </a-form-item>

        <!-- 方法 (Method) -->
        <a-form-item name="methods" label="方法（Method）">
          <a-select
            v-model:value="formState.methods"
            mode="multiple"
            placeholder="方法匹配值，可多选，不填则匹配所有的HTTP方法"
            style="width: 100%"
          >
            <a-select-option value="GET">GET</a-select-option>
            <a-select-option value="POST">POST</a-select-option>
            <a-select-option value="PUT">PUT</a-select-option>
            <a-select-option value="DELETE">DELETE</a-select-option>
            <a-select-option value="PATCH">PATCH</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 请求头 (Header) -->
        <a-form-item label="请求头（Header）" tooltip="配置请求头匹配规则">
          <div class="factor-table">
            <a-row class="factor-header" :gutter="8">
              <a-col :span="9">Key</a-col>
              <a-col :span="6">条件</a-col>
              <a-col :span="7">值</a-col>
              <a-col :span="2" style="text-align: center">操作</a-col>
            </a-row>
            <a-row v-for="(item, index) in formState.headers" :key="index" class="factor-row" :gutter="8">
              <a-col :span="9">
                <a-input v-model:value="item.key" placeholder="请输入 Key" />
              </a-col>
              <a-col :span="6">
                <a-select v-model:value="item.matchType" style="width: 100%">
                  <a-select-option value="PRE">前缀匹配</a-select-option>
                  <a-select-option value="EQUAL">精确匹配</a-select-option>
                  <a-select-option value="REGULAR">正则匹配</a-select-option>
                </a-select>
              </a-col>
              <a-col :span="7">
                <a-input v-model:value="item.matchValue" placeholder="请输入值" />
              </a-col>
              <a-col :span="2" style="text-align: center">
                <a-button type="link" danger @click="removeHeader(index)" style="padding: 0">
                  <template #icon><DeleteOutlined /></template>
                </a-button>
              </a-col>
            </a-row>
          </div>
          <div style="margin-top: 8px">
            <span class="add-param-btn" @click="addHeader">
              <PlusOutlined style="margin-right: 4px" />参数
            </span>
          </div>
        </a-form-item>

        <!-- URL 参数 (Query) -->
        <a-form-item label="URL 参数（Query）" tooltip="配置 URL 查询参数匹配规则">
          <div class="factor-table">
            <a-row class="factor-header" :gutter="8">
              <a-col :span="9">Query Key</a-col>
              <a-col :span="6">条件</a-col>
              <a-col :span="7">值</a-col>
              <a-col :span="2" style="text-align: center">操作</a-col>
            </a-row>
            <a-row v-for="(item, index) in formState.queries" :key="index" class="factor-row" :gutter="8">
              <a-col :span="9">
                <a-input v-model:value="item.key" placeholder="请输入 Query Key" />
              </a-col>
              <a-col :span="6">
                <a-select v-model:value="item.matchType" style="width: 100%">
                  <a-select-option value="PRE">前缀匹配</a-select-option>
                  <a-select-option value="EQUAL">精确匹配</a-select-option>
                  <a-select-option value="REGULAR">正则匹配</a-select-option>
                </a-select>
              </a-col>
              <a-col :span="7">
                <a-input v-model:value="item.matchValue" placeholder="请输入值" />
              </a-col>
              <a-col :span="2" style="text-align: center">
                <a-button type="link" danger @click="removeQuery(index)" style="padding: 0">
                  <template #icon><DeleteOutlined /></template>
                </a-button>
              </a-col>
            </a-row>
          </div>
          <div style="margin-top: 8px">
            <span class="add-param-btn" @click="addQuery">
              <PlusOutlined style="margin-right: 4px" />参数
            </span>
          </div>
        </a-form-item>

        <!-- 前缀裁剪级数 (Strip Prefix) -->
        <a-form-item label="裁剪前缀级数 (Strip Prefix)" tooltip="从前向后裁剪掉请求路径的前 N 级。例如设置为 1 时，请求 /api/v1/user 转发到后端将变为 /v1/user。">
          <a-input-number v-model:value="formState.stripPrefix" :min="0" style="width: 100%" placeholder="请输入裁剪前缀级数，如 1" />
        </a-form-item>

        <!-- 指定位置裁剪级数 (Strip Index) -->
        <a-form-item label="裁剪指定级数 (Strip Index)" tooltip="裁剪掉请求路径中的第 N 级（从1开始计算）。例如设置为 2 时，请求 /api/v1/user 裁剪第2级（v1）转发到后端将变为 /api/user。">
          <a-input-number v-model:value="formState.stripIndex" :min="0" style="width: 100%" placeholder="请输入指定裁剪路径级数，如 2" />
        </a-form-item>

        <!-- 连接与超时细粒度配置 (Timeout Config) -->
        <a-form-item label="配置连接超时" tooltip="开启后可以针对建连、读写和空闲连接自定义超时阈值，留空将采用服务级或全局默认配置。">
          <a-switch v-model:checked="enableTimeout" />
        </a-form-item>

        <template v-if="enableTimeout">
          <a-row :gutter="16">
            <a-col :span="12">
              <a-form-item label="建连超时时间 (秒)" tooltip="建立 TCP 连接的等待超时时间。留空回落为服务级或全局配置，进一步回落为内置默认值 5 秒。">
                <a-input-number v-model:value="formState.timeout.connect" :min="1" style="width: 100%" placeholder="如 5" />
              </a-form-item>
            </a-col>
            <a-col :span="12">
              <a-form-item label="读响应超时时间 (秒)" tooltip="等待读取上游响应数据的超时时间。留空回落为服务级或全局配置，进一步回落为内置默认值(HTTP 30s / WS 300s)。">
                <a-input-number v-model:value="formState.timeout.read" :min="1" style="width: 100%" placeholder="如 30" />
              </a-form-item>
            </a-col>
          </a-row>
          <a-row :gutter="16">
            <a-col :span="12">
              <a-form-item label="写上游超时时间 (秒)" tooltip="向网络 socket 写入请求数据的超时时间。留空回落为服务级或全局配置，进一步回落为内置默认值(HTTP 30s / WS 300s)。">
                <a-input-number v-model:value="formState.timeout.write" :min="1" style="width: 100%" placeholder="如 30" />
              </a-form-item>
            </a-col>
            <a-col :span="12">
              <a-form-item label="连接池空闲超时 (秒)" tooltip="仅对 HTTP 生效。连接池中存活 TCP 连接的空闲清理超时。留空回落为服务级或全局配置，进一步回落为内置默认值 30 秒。">
                <a-input-number v-model:value="formState.timeout.idle" :min="1" style="width: 100%" placeholder="如 60" />
              </a-form-item>
            </a-col>
          </a-row>
        </template>

        <a-form-item label="配置 Keepalive" tooltip="开启后可以自定义 TCP Keepalive 探测逻辑，用来主动清理池中的死连接，防长尾延迟。">
          <a-switch v-model:checked="enableKeepalive" />
        </a-form-item>

        <template v-if="enableKeepalive">
          <a-row :gutter="16">
            <a-col :span="8">
              <a-form-item label="Keepalive 探测时间 (秒)" tooltip="仅对 HTTP 生效。连接池中空闲连接的探测空闲阈值。留空则关闭 TCP Keepalive，或回落到服务/全局配置。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.idle" :min="1" style="width: 100%" placeholder="如 60" />
              </a-form-item>
            </a-col>
            <a-col :span="8">
              <a-form-item label="Keepalive 探测间隔 (秒)" tooltip="TCP 探测包的发送时间间隔。留空则回落到服务/全局配置，进一步回落为缺省值 10 秒。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.interval" :min="1" style="width: 100%" placeholder="如 10" />
              </a-form-item>
            </a-col>
            <a-col :span="8">
              <a-form-item label="Keepalive 最大失败次数" tooltip="判定连接失效的连续探测失败上限。留空则回落到服务/全局配置，进一步回落为缺省值 3 次。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.count" :min="1" style="width: 100%" placeholder="如 3" />
              </a-form-item>
            </a-col>
          </a-row>
        </template>

        <!-- 目标服务类型 -->
        <a-form-item label="目标服务类型">
          <a-radio-group v-model:value="formState.upstreamType">
            <a-radio value="lb">服务发现 (负载均衡)</a-radio>
            <a-radio value="direct">静态直连 (物理地址/外部域名)</a-radio>
          </a-radio-group>
        </a-form-item>

        <!-- 服务发现模式下的下拉框 -->
        <a-form-item
          v-if="formState.upstreamType === 'lb'"
          label="目标微服务"
          name="serviceName"
          required
          :rules="[{ required: true, message: '请选择目标微服务' }]"
        >
          <a-select
            v-model:value="formState.serviceName"
            placeholder="请选择目标微服务"
            style="width: 100%"
          >
            <a-select-option v-for="svc in allServices" :key="svc.name" :value="svc.name">
              {{ svc.name }} (端口: {{ svc.port }})
            </a-select-option>
          </a-select>
        </a-form-item>

        <!-- 静态直连模式下的输入框 -->
        <a-form-item
          v-if="formState.upstreamType === 'direct'"
          label="目标直连地址"
          name="directHost"
          required
          :rules="[{ required: true, message: '请输入直连物理地址或域名' }]"
          tooltip="支持具体的后端节点 IP:Port（如 192.168.1.10:8080）或外部域名（如 http://api.external.com）"
        >
          <a-input v-model:value="formState.directHost" placeholder="例如: 127.0.0.1:8080">
            <template #addonBefore>
              <a-select v-model:value="formState.directProtocol" style="width: 100px">
                <a-select-option value="http://">http://</a-select-option>
                <a-select-option value="https://">https://</a-select-option>
                <a-select-option value="h2c://">h2c://</a-select-option>
                <a-select-option value="h2://">h2://</a-select-option>
                <a-select-option value="ws://">ws://</a-select-option>
                <a-select-option value="wss://">wss://</a-select-option>
              </a-select>
            </template>
          </a-input>
        </a-form-item>

        <!-- 协议类型 (scheme) -->
        <a-form-item v-if="formState.upstreamType === 'lb'" label="协议类型" name="scheme">
          <a-select v-model:value="formState.scheme" placeholder="请选择协议" style="width: 100%">
            <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
            <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
            <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 启用 TLS 加密 (tls) -->
        <a-form-item v-if="formState.upstreamType === 'lb'" label="启用 TLS 加密" name="tls">
          <a-switch v-model:checked="formState.tls" />
        </a-form-item>
      </a-form>
      <template #extra>
        <a-space>
          <a-button @click="closeDrawer">取消</a-button>
          <a-button type="primary" @click="handleDrawerSubmit">确认</a-button>
        </a-space>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { computed, onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { RedoOutlined, PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';
import * as jsYaml from 'js-yaml';
import FaultInjectionForm from '../plugin/components/FaultInjectionForm.vue';
import TrafficColorationForm from '../plugin/components/TrafficColorationForm.vue';
import CanarySplitForm from '../plugin/components/CanarySplitForm.vue';
import MockForm from '../plugin/components/MockForm.vue';
import JwtForm from '../plugin/components/JwtForm.vue';
import ApiKeyForm from '../plugin/components/ApiKeyForm.vue';
import BasicAuthForm from '../plugin/components/BasicAuthForm.vue';
import TrafficMirrorForm from '../plugin/components/TrafficMirrorForm.vue';
import RequestValidatorForm from '../plugin/components/RequestValidatorForm.vue';
import WafLiteForm from '../plugin/components/WafLiteForm.vue';
import ResponseCacheForm from '../plugin/components/ResponseCacheForm.vue';
import CompressionForm from '../plugin/components/CompressionForm.vue';
import RequestTransformForm from '../plugin/components/RequestTransformForm.vue';
import ResponseTransformForm from '../plugin/components/ResponseTransformForm.vue';
import TimeBasedAccessForm from '../plugin/components/TimeBasedAccessForm.vue';
import DebugHeadersForm from '../plugin/components/DebugHeadersForm.vue';
import ConcurrencyLimitForm from '../plugin/components/ConcurrencyLimitForm.vue';
import RequestDecompressionForm from '../plugin/components/RequestDecompressionForm.vue';
import AdaptiveConcurrencyForm from '../plugin/components/AdaptiveConcurrencyForm.vue';
import TrafficLaneForm from '../plugin/components/TrafficLaneForm.vue';
import GrpcGovernanceForm from '../plugin/components/GrpcGovernanceForm.vue';












const loading = ref(false);
const expandedRowKeys = ref<string[]>([]);
const rawDataSource = ref<any[]>([]);
const filteredDataSource = ref<any[]>([]);
const availablePlugins = ref<any[]>([]);
const routePluginsMap = ref<Record<string, any[]>>({});

const nameOptions = ref<{ label: string; value: string }[]>([]);
const domainOptions = ref<{ label: string; value: string }[]>([]);
const serviceOptions = ref<{ label: string; value: string }[]>([]);
const domainListOptions = ref<{ label: string; value: string }[]>([]);
const allServices = ref<any[]>([]);

const filterState = reactive({
  names: [] as string[],
  domains: [] as string[],
  services: [] as string[]
});

const columns = [
  { title: '路由名称', dataIndex: 'name', key: 'name', width: 160 },
  { title: '优先级', dataIndex: 'order', key: 'order', width: 85 },
  { title: '关联域名', dataIndex: 'domains', key: 'domains' },
  { title: '匹配路径', dataIndex: 'paths', key: 'paths', width: 140 },
  { title: '请求方法', dataIndex: 'methods', key: 'methods', width: 110 },
  { title: 'Query断言', dataIndex: 'queries', key: 'queries', width: 140 },
  { title: '目标服务', dataIndex: 'services', key: 'services' },
  { title: '操作', key: 'action', width: 160 }
];

const pluginColumns = [
  { title: '插件名称', dataIndex: 'title', key: 'title', width: 200 },
  { title: '执行优先级', dataIndex: 'priority', key: 'priority', width: 120 },
  { title: '插件描述', dataIndex: 'description', key: 'description' },
  { title: '操作', key: 'action', width: 100 }
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: ''
});

const enableTimeout = ref(false);
const enableKeepalive = ref(false);
const formRef = ref();
const formState = reactive({
  name: '',
  order: 0 as number,
  domains: [] as string[],
  // 无法无损转为普通域名的原始 Host 匹配器(非平凡正则/前缀),原样往返
  hostMatcher: null as { type: string; pattern?: string; value?: string } | null,
  paths: ['/api'] as string[],
  methods: [] as string[],
  headers: [] as { key: string; matchType: string; matchValue: string }[],
  queries: [] as { key: string; matchType: string; matchValue: string }[],
  stripPrefix: 1 as number | null,
  stripIndex: null as number | null,
  timeout: {
    connect: null as number | null,
    read: null as number | null,
    write: null as number | null,
    idle: null as number | null,
    tcpKeepalive: {
      idle: null as number | null,
      interval: null as number | null,
      count: null as number | null
    }
  },
  upstreamType: 'lb' as 'lb' | 'direct',
  serviceName: '',
  directHost: '',
  directProtocol: 'http://',
  isWebsocket: false,
  scheme: 'http',
  tls: false
});

const fetchRoutes = async () => {
  loading.value = true;
  routePluginsMap.value = {};
  try {
    // 优先加载完服务发现中的全部微服务列表
    await fetchServices();

    const res = await request.get('/routes') as any[];
    rawDataSource.value = res || [];

    nameOptions.value = rawDataSource.value.map((item) => ({ label: item.name, value: item.name }));
    
    const domains = new Set<string>();
    const services = new Set<string>();
    
    // 1. 提取当前路由里已有的全部服务/直连目标
    rawDataSource.value.forEach((item) => {
      item.domains?.forEach((d: string) => domains.add(d));
      if (item.upstreamType === 'lb' && item.serviceName) {
        services.add(item.serviceName);
      } else if (item.upstreamType === 'direct' && item.directHost) {
        services.add(item.directHost);
      }
    });

    // 2. 将服务发现中的所有微服务并入服务筛选选项，做去重并集
    allServices.value.forEach((s) => {
      if (s.name) {
        services.add(s.name);
      }
    });

    domainOptions.value = Array.from(domains).map((d) => ({ label: d, value: d }));
    serviceOptions.value = Array.from(services).map((s) => ({ label: s, value: s }));

    const plugins = await request.get('/global-plugins') as any[];
    availablePlugins.value = plugins || [];

    handleSearch();
    expandedRowKeys.value.forEach(name => {
      fetchRoutePlugins(name);
    });
  } catch (error) {
    message.error('加载路由列表失败');
  } finally {
    loading.value = false;
  }
};

const handleSearch = () => {
  let list = [...rawDataSource.value];
  if (filterState.names.length > 0) {
    list = list.filter((r) => filterState.names.includes(r.name));
  }
  if (filterState.domains.length > 0) {
    list = list.filter((r) => r.domains?.some((d: string) => filterState.domains.includes(d)));
  }
  if (filterState.services.length > 0) {
    list = list.filter((r) => {
      if (r.upstreamType === 'lb' && r.serviceName) {
        return filterState.services.includes(r.serviceName);
      } else if (r.upstreamType === 'direct' && r.directHost) {
        return filterState.services.includes(r.directHost);
      }
      return false;
    });
  }
  filteredDataSource.value = list;
};

const handleReset = () => {
  filterState.names = [];
  filterState.domains = [];
  filterState.services = [];
  handleSearch();
};

const fetchRoutePlugins = async (routeName: string) => {
  try {
    const plugins = await request.get(`/routes/${routeName}/plugins`) as any[];
    routePluginsMap.value[routeName] = (plugins || [])
      .filter((p: any) => p.enabled)
      .sort((a: any, b: any) => (a.priority || 0) - (b.priority || 0));
  } catch (e) {
    message.error(`加载路由 ${routeName} 的插件列表失败`);
  }
};

const handleExpand = (expanded: boolean, record: any) => {
  if (expanded) {
    fetchRoutePlugins(record.name);
  }
};

const handleEditPlugin = (routeRecord: any, pluginRecord: any) => {
  routePluginDrawer.value.routeName = routeRecord.name;
  showRoutePluginConfigDrawer(pluginRecord);
};

const getEnabledPlugins = (record: any) => {
  return routePluginsMap.value[record.name] || [];
};

// ==================== 路由级插件配置 ====================
const routePluginDrawer = ref({
  visible: false,
  loading: false,
  routeName: '',
  activeCategory: 'all',
  allPlugins: [] as any[],
  filteredPlugins: [] as any[]
});

const routePluginConfigDrawer = ref({
  visible: false,
  saving: false,
  plugin: null as any,
  enabled: false,
  priority: 0,
  configYaml: '',
  activeTabKey: 'form',
  isYamlValid: true
});

const filterRoutePlugins = () => {
  const cat = routePluginDrawer.value.activeCategory;
  if (cat === 'all') {
    routePluginDrawer.value.filteredPlugins = [...routePluginDrawer.value.allPlugins];
  } else {
    routePluginDrawer.value.filteredPlugins = routePluginDrawer.value.allPlugins.filter(p => p.category === cat);
  }
};

const showRoutePluginDrawer = async (record: any) => {
  routePluginDrawer.value.visible = true;
  routePluginDrawer.value.routeName = record.name;
  routePluginDrawer.value.activeCategory = 'all';
  routePluginDrawer.value.loading = true;
  try {
    const plugins = await request.get(`/routes/${record.name}/plugins`) as any[];
    routePluginDrawer.value.allPlugins = plugins || [];
    filterRoutePlugins();
  } catch (e) {
    message.error('加载路由插件列表失败');
  } finally {
    routePluginDrawer.value.loading = false;
  }
};

const closeRoutePluginDrawer = () => {
  routePluginDrawer.value.visible = false;
};

const showRoutePluginConfigDrawer = (plugin: any) => {
  routePluginConfigDrawer.value.plugin = plugin;
  routePluginConfigDrawer.value.enabled = plugin.enabled;
  routePluginConfigDrawer.value.priority = plugin.priority !== undefined ? plugin.priority : 0;
  routePluginConfigDrawer.value.activeTabKey = 'form';
  routePluginConfigDrawer.value.isYamlValid = true;

  // 载入默认 YAML（若已配置则回显，否则按插件类型生成默认值）
  let defaultYaml = '';
  if (plugin.name === 'Header') {
    defaultYaml = `rules:\n  - action: add\n    target: request\n    name: X-Custom-Header\n    value: value`;
  } else if (plugin.name === 'ApiSignature') {
    defaultYaml = `clock_skew_seconds: 300\napp_secrets:\n  my_app_key: my_app_secret`;
  } else if (plugin.name === 'CircuitBreaker') {
    defaultYaml = `failure_rate_threshold: 0.5\nslow_call_rate_threshold: 0.5\nslow_call_duration_ms: 1000\nsliding_window_size: 20\nminimum_number_of_calls: 10\nwait_duration_in_open_state: 15\nfallback_status: 503\nfallback_body: ''`;
  } else if (plugin.name === 'Cors') {
    defaultYaml = `allow_origins:\n  - '*'\nallow_methods:\n  - GET\n  - POST\nallow_headers:\n  - Content-Type\nallow_credentials: true\nmax_age: 3600`;
  } else if (plugin.name === 'GrayRelease') {
    defaultYaml = `header_name: X-Beta-User`;
  } else if (plugin.name === 'IPRestriction') {
    defaultYaml = `allow_list:\n  - 127.0.0.1\ndeny_list: []`;
  } else if (plugin.name === 'RateLimit') {
    defaultYaml = `algorithm:\n  type: TokenBucket\n  capacity: 100\n  refill_rate: 10\nkey:\n  type: Ip\nrejected_status: 429\nrejected_message: '{"error": "Too Many Requests"}'`;
  } else if (plugin.name === 'Redirect') {
    defaultYaml = `status: 302\nlocation: https://example.com`;
  } else if (plugin.name === 'RequestId') {
    defaultYaml = `header_name: X-Request-ID\nalgorithm: uuid`;
  } else if (plugin.name === 'BodySizeLimit') {
    defaultYaml = `max_request_size: 1048576\nmax_response_size: 10485760`;
  } else if (plugin.name === 'CanarySplit') {
    defaultYaml = `meta_key: version\nmeta_value: 2.0.0\nweight: 5.0\nauto_fallback: true`;
  }

  routePluginConfigDrawer.value.configYaml = plugin.configYaml || defaultYaml;
  // 初始化表单字段
  syncRpcYamlToForm(routePluginConfigDrawer.value.configYaml, plugin.name);
  routePluginConfigDrawer.value.visible = true;
};

const closeRoutePluginConfigDrawer = () => {
  routePluginConfigDrawer.value.visible = false;
};

const handleRoutePluginTabChange = (key: string) => {
  const pluginName = routePluginConfigDrawer.value.plugin?.name;
  if (!pluginName) return;
  if (key === 'form') {
    syncRpcYamlToForm(routePluginConfigDrawer.value.configYaml, pluginName);
  } else {
    syncRpcFormToYaml();
  }
};

const handleRpcYamlBlur = () => {
  const pluginName = routePluginConfigDrawer.value.plugin?.name;
  if (pluginName) syncRpcYamlToForm(routePluginConfigDrawer.value.configYaml, pluginName);
};

// 路由插件各专属表单状态

const rpcHeaderRulesFormState = reactive({
  rules: [] as { action: string; target: string; name: string; value?: string }[]
});
const rpcApiSigFormState = reactive({ clock_skew_seconds: 300, app_secrets: [] as { key: string; value: string }[] });
const rpcCbFormState = reactive({
  failure_rate_threshold: 0.5, slow_call_rate_threshold: 0.5,
  slow_call_duration_ms: 1000, sliding_window_size: 20,
  minimum_number_of_calls: 10, wait_duration_in_open_state: 15,
  fallback_status: 503, fallback_body: ''
});
const rpcCorsFormState = reactive({
  allow_origins: [] as string[], allow_methods: [] as string[],
  allow_headers: [] as string[], allow_credentials: true, max_age: 3600
});
const rpcGrayFormState = reactive({ header_name: 'X-Beta-User' });
const rpcIpFormState = reactive({ allow_list: [] as string[], deny_list: [] as string[] });
const rpcRateLimitFormState = reactive({
  algo_type: 'TokenBucket', capacity: 100, refill_rate: 10,
  window_ms: 1000, max_requests: 10,
  key_type: 'None', key_header_name: '',
  rejected_status: 429, rejected_message: '{"error": "Too Many Requests"}'
});
const rpcRedirectFormState = reactive({ status: 302, location: '' });

const rpcRequestIdFormState = reactive({ header_name: 'X-Request-ID', algorithm: 'uuid' });
const rpcSizeLimitFormState = reactive({
  max_request_size: 1048576,
  max_response_size: 10485760,
});

// 表单 → YAML 同步
const syncRpcFormToYaml = () => {
  const name = routePluginConfigDrawer.value.plugin?.name;
  if (!name) return;
  let obj: any = {};
  if (name === 'Header') {
    obj = {
      rules: rpcHeaderRulesFormState.rules.map(rule => {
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
  } else if (name === 'ApiSignature') {
    obj = { clock_skew_seconds: rpcApiSigFormState.clock_skew_seconds, app_secrets: Object.fromEntries(rpcApiSigFormState.app_secrets.map(i => [i.key, i.value])) };
  } else if (name === 'CircuitBreaker') {
    obj = { ...rpcCbFormState };
  } else if (name === 'Cors') {
    obj = { ...rpcCorsFormState };
  } else if (name === 'GrayRelease') {
    obj = { header_name: rpcGrayFormState.header_name };
  } else if (name === 'IPRestriction') {
    obj = { allow_list: [...rpcIpFormState.allow_list], deny_list: [...rpcIpFormState.deny_list] };
  } else if (name === 'RateLimit') {
    const algoKey = rpcRateLimitFormState.algo_type === 'TokenBucket'
      ? { type: 'TokenBucket', capacity: rpcRateLimitFormState.capacity, refill_rate: rpcRateLimitFormState.refill_rate }
      : { type: 'SlidingWindow', window_ms: rpcRateLimitFormState.window_ms, max_requests: rpcRateLimitFormState.max_requests };
    const keyObj: any = rpcRateLimitFormState.key_type === 'None' ? null
      : rpcRateLimitFormState.key_type === 'Header'
        ? { type: 'Header', name: rpcRateLimitFormState.key_header_name }
        : { type: rpcRateLimitFormState.key_type };
    obj = { algorithm: algoKey, ...(keyObj ? { key: keyObj } : {}), rejected_status: rpcRateLimitFormState.rejected_status, rejected_message: rpcRateLimitFormState.rejected_message };
  } else if (name === 'Redirect') {
    obj = { status: rpcRedirectFormState.status, location: rpcRedirectFormState.location };

  } else if (name === 'RequestId') {
    obj = { header_name: rpcRequestIdFormState.header_name, algorithm: rpcRequestIdFormState.algorithm };
  } else if (name === 'BodySizeLimit') {
    obj = {
      max_request_size: rpcSizeLimitFormState.max_request_size,
      max_response_size: rpcSizeLimitFormState.max_response_size,
    };
  } else {
    // 不在内建表单状态列表内的插件(CanarySplit/TrafficColoration/
    // FaultInjection/Jwt 等)由各自 Form 组件通过 v-model 直接维护 configYaml:
    // 直接返回,严禁用空对象覆盖用户已填写的配置(否则保存时配置被重置为 {} 提交)。
    return;
  }
  try {
    routePluginConfigDrawer.value.configYaml = jsYaml.dump(obj, { indent: 2 });
    routePluginConfigDrawer.value.isYamlValid = true;
  } catch { /* ignore */ }
};

// YAML → 表单同步
const syncRpcYamlToForm = (yamlStr: string, pluginName: string) => {
  // 空配置(未配置过的插件)视为有效,跳过 jsYaml.load:js-yaml 对空字符串
  // 会抛 "expected a document, but the input is empty",误报语法错误。
  // 各独立 Form 组件(v-model)在空配置时会自行 emit 默认 YAML。
  if (!yamlStr || !yamlStr.trim()) {
    routePluginConfigDrawer.value.isYamlValid = true;
    return;
  }
  try {
    const obj = jsYaml.load(yamlStr) as any;
    routePluginConfigDrawer.value.isYamlValid = true;
    if (pluginName === 'Header') {
      rpcHeaderRulesFormState.rules = Array.isArray(obj?.rules) ? obj.rules.map((r: any) => ({
        action: r.action || 'add',
        target: r.target || 'request',
        name: r.name || '',
        value: r.value !== undefined ? String(r.value) : undefined
      })) : [];
    } else if (pluginName === 'ApiSignature') {
      rpcApiSigFormState.clock_skew_seconds = obj?.clock_skew_seconds ?? 300;
      rpcApiSigFormState.app_secrets = Object.entries(obj?.app_secrets || {}).map(([k, v]) => ({ key: k, value: String(v) }));
    } else if (pluginName === 'CircuitBreaker') {
      Object.assign(rpcCbFormState, { failure_rate_threshold: obj?.failure_rate_threshold ?? 0.5, slow_call_rate_threshold: obj?.slow_call_rate_threshold ?? 0.5, slow_call_duration_ms: obj?.slow_call_duration_ms ?? 1000, sliding_window_size: obj?.sliding_window_size ?? 20, minimum_number_of_calls: obj?.minimum_number_of_calls ?? 10, wait_duration_in_open_state: obj?.wait_duration_in_open_state ?? 15, fallback_status: obj?.fallback_status ?? 503, fallback_body: obj?.fallback_body ?? '' });
    } else if (pluginName === 'Cors') {
      Object.assign(rpcCorsFormState, { allow_origins: obj?.allow_origins ?? [], allow_methods: obj?.allow_methods ?? [], allow_headers: obj?.allow_headers ?? [], allow_credentials: obj?.allow_credentials ?? true, max_age: obj?.max_age ?? 3600 });
    } else if (pluginName === 'GrayRelease') {
      rpcGrayFormState.header_name = obj?.header_name ?? 'X-Beta-User';
    } else if (pluginName === 'IPRestriction') {
      rpcIpFormState.allow_list = obj?.allow_list ?? [];
      rpcIpFormState.deny_list = obj?.deny_list ?? [];
    } else if (pluginName === 'RateLimit') {
      const algo = obj?.algorithm || {};
      rpcRateLimitFormState.algo_type = algo.type === 'SlidingWindow' ? 'SlidingWindow' : 'TokenBucket';
      rpcRateLimitFormState.capacity = algo.capacity ?? 100;
      rpcRateLimitFormState.refill_rate = algo.refill_rate ?? 10;
      rpcRateLimitFormState.window_ms = algo.window_ms ?? 1000;
      rpcRateLimitFormState.max_requests = algo.max_requests ?? 10;
      const key = obj?.key;
      rpcRateLimitFormState.key_type = key ? (key.type ?? 'None') : 'None';
      rpcRateLimitFormState.key_header_name = key?.name ?? '';
      rpcRateLimitFormState.rejected_status = obj?.rejected_status ?? 429;
      rpcRateLimitFormState.rejected_message = obj?.rejected_message ?? '';
    } else if (pluginName === 'Redirect') {
      rpcRedirectFormState.status = obj?.status ?? 302;
      rpcRedirectFormState.location = obj?.location ?? '';

    } else if (pluginName === 'RequestId') {
      rpcRequestIdFormState.header_name = obj?.header_name ?? 'X-Request-ID';
      rpcRequestIdFormState.algorithm = obj?.algorithm ?? 'uuid';
    } else if (pluginName === 'BodySizeLimit') {
      rpcSizeLimitFormState.max_request_size = obj?.max_request_size ?? 1048576;
      rpcSizeLimitFormState.max_response_size = obj?.max_response_size ?? 10485760;
    }
  } catch {
    routePluginConfigDrawer.value.isYamlValid = false;
  }
};

const addRpcHeaderRule = () => {
  rpcHeaderRulesFormState.rules.push({ action: 'add', target: 'request', name: '', value: '' });
  syncRpcFormToYaml();
};

const removeRpcHeaderRule = (index: number) => {
  rpcHeaderRulesFormState.rules.splice(index, 1);
  if (rpcHeaderRulesFormState.rules.length === 0) {
    rpcHeaderRulesFormState.rules.push({ action: 'add', target: 'request', name: '', value: '' });
  }
  syncRpcFormToYaml();
};

const handleRoutePluginConfigSubmit = async () => {
  const routeName = routePluginDrawer.value.routeName;
  const pluginName = routePluginConfigDrawer.value.plugin?.name;
  if (!routeName || !pluginName) return;

  // 若当前在表单 Tab，先同步至 YAML
  if (routePluginConfigDrawer.value.activeTabKey === 'form') {
    syncRpcFormToYaml();
  }

  routePluginConfigDrawer.value.saving = true;
  try {
    await request.put(`/routes/${routeName}/plugins/${pluginName}`, {
      enabled: routePluginConfigDrawer.value.enabled,
      configYaml: routePluginConfigDrawer.value.configYaml,
      priority: routePluginConfigDrawer.value.priority
    });
    message.success('路由插件配置保存成功');
    closeRoutePluginConfigDrawer();
    // 刷新插件列表
    const plugins = await request.get(`/routes/${routeName}/plugins`) as any[];
    routePluginsMap.value[routeName] = (plugins || [])
      .filter((p: any) => p.enabled)
      .sort((a: any, b: any) => (a.priority || 0) - (b.priority || 0));
    routePluginDrawer.value.allPlugins = plugins || [];
    filterRoutePlugins();
  } catch (e) {
    // 后端保存前预检会返回 400 + 具体原因(如插件配置缺必填字段),透传给用户
    const detail = (e as any)?.response?.data?.message;
    message.error(detail ? `保存路由插件配置失败: ${detail}` : '保存路由插件配置失败');
  } finally {
    routePluginConfigDrawer.value.saving = false;
  }
};

const handleDelete = async (name: string) => {
  try {
    await request.delete(`/routes/${name}`);
    message.success('删除路由成功');
    fetchRoutes();
  } catch (error) {
    message.error('删除路由失败');
  }
};

const addHeader = () => {
  formState.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' });
};

const removeHeader = (index: number) => {
  formState.headers.splice(index, 1);
  if (formState.headers.length === 0) {
    formState.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' });
  }
};

const addQuery = () => {
  formState.queries.push({ key: '', matchType: 'EQUAL', matchValue: '' });
};

const removeQuery = (index: number) => {
  formState.queries.splice(index, 1);
  if (formState.queries.length === 0) {
    formState.queries.push({ key: '', matchType: 'EQUAL', matchValue: '' });
  }
};

const addPath = () => {
  formState.paths.push('');
};

const removePath = (index: number) => {
  if (formState.paths.length > 1) {
    formState.paths.splice(index, 1);
  }
};



const fetchServices = async () => {
  try {
    const res = await request.get('/services') as any[];
    allServices.value = res || [];
  } catch (error) {
    console.error('加载服务列表失败', error);
  }
};

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  enableTimeout.value = false;
  enableKeepalive.value = false;
  
  formState.name = '';
  formState.order = 0;
  formState.domains = [];
  formState.hostMatcher = null;
  formState.paths = [''];
  formState.methods = [];
  formState.headers = [{ key: '', matchType: 'EQUAL', matchValue: '' }];
  formState.queries = [{ key: '', matchType: 'EQUAL', matchValue: '' }];
  formState.stripPrefix = null;
  formState.stripIndex = null;
  formState.timeout = {
    connect: null,
    read: null,
    write: null,
    idle: null,
    tcpKeepalive: {
      idle: null,
      interval: null,
      count: null
    }
  };
  formState.upstreamType = 'lb';
  formState.serviceName = '';
  formState.directHost = '';
  formState.directProtocol = 'http://';
  formState.isWebsocket = false;
  formState.scheme = 'http';
  formState.tls = false;
};

// 原始 Host 匹配器的只读展示文案(非平凡正则/前缀无法在 domains 中编辑)
const hostMatcherDescription = computed(() => {
  const m = formState.hostMatcher;
  if (!m) return '';
  if (m.type === 'Regex' && m.pattern) {
    return `该路由含原始 Host 正则 ${m.pattern},保存时原样保留(无法在域名列表中编辑)`;
  }
  if (m.type === 'Prefix' && m.value) {
    return `该路由含 Host 前缀匹配 ${m.value}*,保存时原样保留(无法在域名列表中编辑)`;
  }
  return '该路由含原始 Host 匹配器,保存时原样保留';
});

const showEditDrawer = (record: any) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.name;
  
  formState.name = record.name;
  formState.order = record.order !== undefined && record.order !== null ? record.order : 0;
  formState.domains = record.domains ? [...record.domains] : [];
  // 原始 Host 匹配器原样透传:不传则保存时 Host 限制被静默删除(fail-open)
  formState.hostMatcher = record.hostMatcher ? JSON.parse(JSON.stringify(record.hostMatcher)) : null;
  formState.paths = record.paths && record.paths.length > 0 ? [...record.paths] : ['/'];
  formState.methods = record.methods ? [...record.methods] : [];
  formState.headers = record.headers && record.headers.length > 0 ? JSON.parse(JSON.stringify(record.headers)) : [{ key: '', matchType: 'EQUAL', matchValue: '' }];
  formState.queries = record.queries && record.queries.length > 0 ? JSON.parse(JSON.stringify(record.queries)) : [{ key: '', matchType: 'EQUAL', matchValue: '' }];
  formState.stripPrefix = record.stripPrefix !== undefined ? record.stripPrefix : null;
  formState.stripIndex = record.stripIndex !== undefined ? record.stripIndex : null;
  if (record.timeout) {
    enableTimeout.value = !!(record.timeout.connect || record.timeout.read || record.timeout.write || record.timeout.idle);
    enableKeepalive.value = !!(record.timeout.tcp_keepalive && record.timeout.tcp_keepalive.idle);
    formState.timeout = {
      connect: record.timeout.connect ?? null,
      read: record.timeout.read ?? null,
      write: record.timeout.write ?? null,
      idle: record.timeout.idle ?? null,
      tcpKeepalive: {
        idle: record.timeout.tcp_keepalive?.idle ?? null,
        interval: record.timeout.tcp_keepalive?.interval ?? null,
        count: record.timeout.tcp_keepalive?.count ?? null
      }
    };
  } else {
    enableTimeout.value = false;
    enableKeepalive.value = false;
    formState.timeout = {
      connect: null,
      read: null,
      write: null,
      idle: null,
      tcpKeepalive: {
        idle: null,
        interval: null,
        count: null
      }
    };
  }
  
  formState.upstreamType = record.upstreamType || 'lb';
  formState.serviceName = record.serviceName || '';
  
  // 直连地址切割
  const rawDirectHost = record.directHost || '';
  let protocol = 'http://';
  let host = rawDirectHost;
  const prefixes = ['http://', 'https://', 'h2c://', 'h2://', 'ws://', 'wss://'];
  for (const p of prefixes) {
    if (rawDirectHost.toLowerCase().startsWith(p)) {
      protocol = p;
      host = rawDirectHost.substring(p.length);
      break;
    }
  }
  formState.directProtocol = protocol;
  formState.directHost = host;
  
  formState.isWebsocket = !!record.isWebsocket;
  formState.scheme = record.scheme || 'http';
  formState.tls = !!record.tls;
};

const closeDrawer = () => {
  drawerState.visible = false;
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();

    let directHostVal = '';
    if (formState.upstreamType === 'direct') {
      let hostPart = (formState.directHost || '').trim();
      // 防呆：剥离强行输入的协议
      const prefixes = ['http://', 'https://', 'h2c://', 'h2://', 'ws://', 'wss://'];
      for (const p of prefixes) {
        if (hostPart.toLowerCase().startsWith(p)) {
          hostPart = hostPart.substring(p.length);
          break;
        }
      }
      formState.directHost = hostPart;
      directHostVal = formState.directProtocol + hostPart;
    }

    const payload = {
      name: formState.name,
      order: formState.order,
      domains: [...formState.domains],
      hostMatcher: formState.hostMatcher,
      paths: formState.paths.filter(p => p.trim() !== ''),
      methods: [...formState.methods],
      headers: formState.headers.filter(h => h.key && h.key.trim() !== ''),
      queries: formState.queries.filter(q => q.key && q.key.trim() !== ''),
      stripPrefix: formState.stripPrefix,
      timeout: (() => {
        const t = formState.timeout;
        const hasT = enableTimeout.value && (t.connect || t.read || t.write || t.idle);
        const hasK = enableKeepalive.value && t.tcpKeepalive.idle;
        if (!hasT && !hasK) {
          return null;
        }
        const res: any = {};
        if (enableTimeout.value) {
          if (t.connect !== null && t.connect !== undefined) res.connect = t.connect;
          if (t.read !== null && t.read !== undefined) res.read = t.read;
          if (t.write !== null && t.write !== undefined) res.write = t.write;
          if (t.idle !== null && t.idle !== undefined) res.idle = t.idle;
        }
        if (enableKeepalive.value) {
          res.tcp_keepalive = {};
          if (t.tcpKeepalive.idle !== null && t.tcpKeepalive.idle !== undefined) res.tcp_keepalive.idle = t.tcpKeepalive.idle;
          if (t.tcpKeepalive.interval !== null && t.tcpKeepalive.interval !== undefined) res.tcp_keepalive.interval = t.tcpKeepalive.interval;
          if (t.tcpKeepalive.count !== null && t.tcpKeepalive.count !== undefined) res.tcp_keepalive.count = t.tcpKeepalive.count;
        }
        return res;
      })(),
      upstreamType: formState.upstreamType,
      serviceName: formState.upstreamType === 'lb' ? formState.serviceName : '',
      directHost: formState.upstreamType === 'direct' ? directHostVal : '',
      isWebsocket: formState.scheme === 'websocket',
      scheme: formState.scheme,
      tls: formState.tls
    };
    
    if (drawerState.isEdit) {
      await request.put(`/routes/${drawerState.editName}`, payload);
      message.success('修改路由成功');
    } else {
      await request.post('/routes', payload);
      message.success('创建路由成功');
    }
    
    closeDrawer();
    fetchRoutes();
  } catch (err: any) {
    console.error(err);
    if (err.response && err.response.data && err.response.data.message) {
      message.error(err.response.data.message);
    } else {
      message.error(drawerState.isEdit ? '修改路由失败' : '创建路由失败');
    }
  }
};

const fetchDomainList = async () => {
  try {
    const res = await request.get('/domains') as any[];
    domainListOptions.value = (res || []).map((d: any) => ({
      label: d.name,
      value: d.name
    }));
  } catch (error) {
    console.error('获取域名列表失败', error);
  }
};

onMounted(() => {
  fetchRoutes();
  fetchServices();
  fetchDomainList();
});
</script>

<style scoped>
.search-form {
  background: #fafafa;
  padding: 24px 24px 0 24px;
  border-radius: 8px;
  margin-bottom: 24px;
  border: 1px solid #f0f0f0;
}

/* 完美还原 React 版 FactorGroup 的表格样式 */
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

/* 还原极简蓝色 '+ 参数' 按钮布局 */
.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  user-select: none;
  transition: color 0.3s;
}

.search-form-container {
  background: #fafafa;
  border: 1px solid #f0f0f0;
  border-radius: 8px;
  padding: 16px 24px;
  margin-bottom: 24px;
  display: flex;
  justify-content: space-between;
  align-items: center;
  flex-wrap: wrap;
  gap: 12px 24px;
}

.add-param-btn:hover {
  color: #40a9ff;
}
</style>
