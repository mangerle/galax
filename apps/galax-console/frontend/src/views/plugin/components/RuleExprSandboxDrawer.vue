<template>
  <AppDrawer
    :open="open"
    title="RuleExpr 表达式演练沙箱"
    subtitle="使用数据面同源 Rust 引擎实时编译与求值，验证规则表达式与内建函数"
    :width="680"
    @close="emit('close')"
  >
    <a-form layout="vertical" class="sandbox-form">
      <a-row :gutter="12">
        <a-col :span="12">
          <a-form-item label="演练模式">
            <a-radio-group v-model:value="form.mode" class="segmented-radio">
              <a-radio-button value="bool">布尔条件 (when)</a-radio-button>
              <a-radio-button value="value">值提取 (限流 Key)</a-radio-button>
            </a-radio-group>
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="生命周期阶段">
            <a-select v-model:value="form.phase">
              <a-select-option value="request">请求阶段 (Request)</a-select-option>
              <a-select-option value="response">响应阶段 (Response)</a-select-option>
              <a-select-option value="route_match">路由匹配阶段 (RouteMatch)</a-select-option>
            </a-select>
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item label="快捷示例">
        <a-space wrap>
          <a-button size="small" @click="applyPreset('regex_cidr')">正则 + CIDR 网段</a-button>
          <a-button size="small" @click="applyPreset('hmac')">HMAC-SHA256 验签</a-button>
          <a-button size="small" @click="applyPreset('jwt')">JWT Claim 提取</a-button>
          <a-button size="small" @click="applyPreset('time')">时段控制</a-button>
        </a-space>
      </a-form-item>

      <a-form-item label="规则表达式">
        <a-textarea
          v-model:value="form.expression"
          :rows="3"
          placeholder='例如: regex_match(request.path, "^/api/v[0-9]+/") && cidr_match(request.client_ip, "10.0.0.0/8")'
        />
      </a-form-item>

      <a-divider orientation="left">模拟请求 / 响应上下文</a-divider>
      <a-row :gutter="12">
        <a-col :span="8">
          <a-form-item label="HTTP 方法">
            <a-select v-model:value="form.method">
              <a-select-option value="GET">GET</a-select-option>
              <a-select-option value="POST">POST</a-select-option>
              <a-select-option value="PUT">PUT</a-select-option>
              <a-select-option value="DELETE">DELETE</a-select-option>
            </a-select>
          </a-form-item>
        </a-col>
        <a-col :span="16">
          <a-form-item label="请求路径">
            <a-input v-model:value="form.path" placeholder="/api/v1/orders" />
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="12">
        <a-col :span="12">
          <a-form-item label="Host">
            <a-input v-model:value="form.host" placeholder="api.example.com" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="客户端 IP">
            <a-input v-model:value="form.clientIp" placeholder="10.10.1.8" />
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="12">
        <a-col :span="12">
          <a-form-item label="请求头 (JSON 对象)">
            <a-textarea v-model:value="form.headersJson" :rows="3" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item label="Query 参数 (JSON 对象)">
            <a-textarea v-model:value="form.queryJson" :rows="3" />
          </a-form-item>
        </a-col>
      </a-row>
      <a-row v-if="form.phase === 'response'" :gutter="12">
        <a-col :span="8">
          <a-form-item label="响应状态码">
            <a-input v-model:value="form.responseStatus" placeholder="200" />
          </a-form-item>
        </a-col>
        <a-col :span="16">
          <a-form-item label="响应头 (JSON 对象)">
            <a-input v-model:value="form.responseHeadersJson" placeholder='{"X-Upstream":"v2"}' />
          </a-form-item>
        </a-col>
      </a-row>

      <div class="sandbox-actions">
        <a-button type="primary" :loading="running" @click="runSandbox">立即演练求值</a-button>
      </div>

      <div v-if="result" class="sandbox-result">
        <a-alert
          v-if="!result.compiled"
          type="error"
          show-icon
          message="表达式编译失败"
          :description="result.compileError || '语法或阶段约束不合法'"
        />
        <a-alert
          v-else-if="form.mode === 'bool'"
          :type="result.matched ? 'success' : 'warning'"
          show-icon
          :message="result.matched ? '命中规则 (true)' : '未命中规则 (false)'"
          description="表达式编译通过并已在模拟上下文上完成求值"
        />
        <a-alert
          v-else
          type="info"
          show-icon
          message="值提取求值结果"
          :description="result.evaluatedValue === '' ? '(空字符串)' : result.evaluatedValue"
        />
      </div>
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { reactive, ref } from 'vue'
import { message } from 'ant-design-vue'
import AppDrawer from '../../../components/AppDrawer.vue'
import { pluginApi } from '../../../api/console'

defineProps<{ open: boolean }>()
const emit = defineEmits<{ (e: 'close'): void }>()

const running = ref(false)
const result = ref<{
  compiled: boolean
  compileError?: string | null
  matched?: boolean | null
  evaluatedValue?: string | null
} | null>(null)

const form = reactive({
  mode: 'bool' as 'bool' | 'value',
  phase: 'request' as 'route_match' | 'request' | 'response',
  expression:
    'regex_match(request.path, "^/api/v[0-9]+/orders$") && cidr_match(request.client_ip, "10.0.0.0/8")',
  method: 'POST',
  path: '/api/v1/orders',
  host: 'api.example.com',
  clientIp: '10.10.1.8',
  headersJson: '{\n  "X-Tenant": "acme",\n  "X-Encoded": "Z2FsYXg="\n}',
  queryJson: '{\n  "env": "gray"\n}',
  responseStatus: '200',
  responseHeadersJson: '{}',
})

function applyPreset(name: 'regex_cidr' | 'hmac' | 'jwt' | 'time') {
  result.value = null
  if (name === 'regex_cidr') {
    form.mode = 'bool'
    form.phase = 'request'
    form.expression =
      'regex_match(request.path, "^/api/v[0-9]+/orders$") && cidr_match(request.client_ip, "10.0.0.0/8")'
  } else if (name === 'hmac') {
    form.mode = 'value'
    form.phase = 'request'
    form.expression = 'hmac_sha256(concat(request.method, ":", request.path), "my-secret")'
  } else if (name === 'jwt') {
    form.mode = 'value'
    form.phase = 'request'
    form.expression = 'concat(jwt_claim("sub"), ":", request.header["X-Tenant"])'
  } else if (name === 'time') {
    form.mode = 'bool'
    form.phase = 'request'
    form.expression = 'time_in_range("09:00", "18:00", "Asia/Shanghai")'
  }
}

function parseJsonRecord(raw: string, label: string): Record<string, string> | null {
  try {
    const parsed = JSON.parse(raw || '{}')
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
      message.error(`${label}必须是 JSON 对象`)
      return null
    }
    const out: Record<string, string> = {}
    for (const [k, v] of Object.entries(parsed)) {
      out[k] = String(v ?? '')
    }
    return out
  } catch {
    message.error(`${label} JSON 格式无效`)
    return null
  }
}

async function runSandbox() {
  const headers = parseJsonRecord(form.headersJson, '请求头')
  if (!headers) return
  const query = parseJsonRecord(form.queryJson, 'Query 参数')
  if (!query) return
  const responseHeaders = parseJsonRecord(form.responseHeadersJson, '响应头')
  if (!responseHeaders) return

  running.value = true
  try {
    result.value = await pluginApi.testRuleExpr({
      expression: form.expression,
      mode: form.mode,
      phase: form.phase,
      method: form.method,
      path: form.path,
      host: form.host,
      clientIp: form.clientIp,
      headers,
      query,
      responseStatus: form.responseStatus,
      responseHeaders,
    })
  } catch (err) {
    message.error(err instanceof Error ? err.message : '沙箱求值请求失败')
  } finally {
    running.value = false
  }
}
</script>

<style scoped>
.sandbox-actions {
  margin-top: 8px;
  margin-bottom: 16px;
}
.sandbox-result {
  margin-top: 12px;
}
</style>
