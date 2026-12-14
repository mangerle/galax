<template>
  <a-drawer
    :title="isEdit ? '编辑路由' : '创建路由'"
    placement="right"
    width="640"
    :open="open"
    @close="emit('close')"
  >
    <a-form :model="formState" layout="vertical" ref="formRef">
      <a-form-item
        name="name"
        label="路由名称"
        tooltip="路由唯一标识，不可为空且不能包含控制字符"
        :rules="[
          { required: true, message: '请输入路由名称' },
          { pattern: /^[^\x00-\x1f\x7f]+$/, message: '路由名称不能包含控制字符' },
        ]"
      >
        <a-input
          v-model:value="formState.name"
          placeholder="请输入路由名称，如 custom-api"
          :disabled="isEdit"
        />
      </a-form-item>

      <a-form-item
        name="order"
        label="匹配优先级 (Order)"
        tooltip="数值越小越优先匹配。默认值为 0，可配置负数或正数（如 -10 优先于 0 优先于 10）"
      >
        <a-input-number
          v-model:value="formState.order"
          style="width: 100%"
          placeholder="请输入优先级数值，默认 0，数值越小越优先"
        />
      </a-form-item>

      <a-form-item name="domains" label="关联域名">
        <a-select
          v-model:value="formState.domains"
          mode="tags"
          placeholder="请选择或手动输入关联域名，留空表示关联所有域名"
          style="width: 100%"
          :options="domainOptions"
        />
        <a-alert
          v-if="formState.hostMatcher"
          type="warning"
          show-icon
          style="margin-top: 8px"
          :message="hostMatcherDescription"
        />
      </a-form-item>

      <a-form-item label="匹配路径 (支持多路径 OR 匹配)" required>
        <div
          v-for="(_, index) in formState.paths"
          :key="index"
          style="display: flex; gap: 8px; align-items: center; margin-bottom: 8px"
        >
          <a-input
            v-model:value="formState.paths[index]"
            placeholder="以 / 开头，支持通配符，如 /api/** 或 /user"
            style="flex: 1"
          />
          <a-button
            type="link"
            danger
            :disabled="formState.paths.length === 1"
            style="padding: 0"
            @click="formState.paths.splice(index, 1)"
          >
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </div>
        <div>
          <span class="add-param-btn" @click="formState.paths.push('')">
            <PlusOutlined style="margin-right: 4px" />路径
          </span>
        </div>
      </a-form-item>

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
              <a-button type="link" danger style="padding: 0" @click="formState.headers.splice(index, 1)">
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </a-col>
          </a-row>
        </div>
        <div style="margin-top: 8px">
          <span
            class="add-param-btn"
            @click="formState.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
          >
            <PlusOutlined style="margin-right: 4px" />参数
          </span>
        </div>
      </a-form-item>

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
              <a-button type="link" danger style="padding: 0" @click="formState.queries.splice(index, 1)">
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </a-col>
          </a-row>
        </div>
        <div style="margin-top: 8px">
          <span
            class="add-param-btn"
            @click="formState.queries.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
          >
            <PlusOutlined style="margin-right: 4px" />参数
          </span>
        </div>
      </a-form-item>

      <a-form-item
        label="裁剪前缀级数 (Strip Prefix)"
        tooltip="从前向后裁剪掉请求路径的前 N 级。例如设置为 1 时，请求 /api/v1/user 转发到后端将变为 /v1/user。"
      >
        <a-input-number v-model:value="formState.stripPrefix" :min="0" style="width: 100%" placeholder="请输入裁剪前缀级数，如 1" />
      </a-form-item>

      <a-form-item
        label="裁剪指定级数 (Strip Index)"
        tooltip="裁剪掉请求路径中的第 N 级（从1开始计算）。例如设置为 2 时，请求 /api/v1/user 裁剪第2级（v1）转发到后端将变为 /api/user。"
      >
        <a-input-number v-model:value="formState.stripIndex" :min="0" style="width: 100%" placeholder="请输入指定裁剪路径级数，如 2" />
      </a-form-item>

      <a-form-item label="配置连接超时" tooltip="开启后可以针对建连、读写和空闲连接自定义超时阈值，留空将采用服务级或全局默认配置。">
        <a-switch v-model:checked="enableTimeout" />
      </a-form-item>

      <template v-if="enableTimeout">
        <a-row :gutter="16">
          <a-col :span="12">
            <a-form-item label="建连超时时间 (秒)">
              <a-input-number v-model:value="formState.timeout.connect" :min="1" style="width: 100%" placeholder="如 5" />
            </a-form-item>
          </a-col>
          <a-col :span="12">
            <a-form-item label="读响应超时时间 (秒)">
              <a-input-number v-model:value="formState.timeout.read" :min="1" style="width: 100%" placeholder="如 30" />
            </a-form-item>
          </a-col>
        </a-row>
        <a-row :gutter="16">
          <a-col :span="12">
            <a-form-item label="写上游超时时间 (秒)">
              <a-input-number v-model:value="formState.timeout.write" :min="1" style="width: 100%" placeholder="如 30" />
            </a-form-item>
          </a-col>
          <a-col :span="12">
            <a-form-item label="连接池空闲超时 (秒)">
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
            <a-form-item label="Keepalive 探测时间 (秒)">
              <a-input-number v-model:value="formState.timeout.tcpKeepalive.idle" :min="1" style="width: 100%" placeholder="如 60" />
            </a-form-item>
          </a-col>
          <a-col :span="8">
            <a-form-item label="Keepalive 探测间隔 (秒)">
              <a-input-number v-model:value="formState.timeout.tcpKeepalive.interval" :min="1" style="width: 100%" placeholder="如 10" />
            </a-form-item>
          </a-col>
          <a-col :span="8">
            <a-form-item label="Keepalive 最大失败次数">
              <a-input-number v-model:value="formState.timeout.tcpKeepalive.count" :min="1" style="width: 100%" placeholder="如 3" />
            </a-form-item>
          </a-col>
        </a-row>
      </template>

      <a-form-item label="目标服务类型">
        <a-radio-group v-model:value="formState.upstreamType">
          <a-radio value="lb">服务发现 (负载均衡)</a-radio>
          <a-radio value="direct">静态直连 (物理地址/外部域名)</a-radio>
        </a-radio-group>
      </a-form-item>

      <a-form-item
        v-if="formState.upstreamType === 'lb'"
        label="目标微服务"
        name="serviceName"
        required
        :rules="[{ required: true, message: '请选择目标微服务' }]"
      >
        <a-select v-model:value="formState.serviceName" placeholder="请选择目标微服务" style="width: 100%">
          <a-select-option v-for="svc in services" :key="svc.name" :value="svc.name">
            {{ svc.name }}<template v-if="svc.port"> (端口: {{ svc.port }})</template>
          </a-select-option>
        </a-select>
      </a-form-item>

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

      <a-form-item v-if="formState.upstreamType === 'lb'" label="协议类型" name="scheme">
        <a-select v-model:value="formState.scheme" placeholder="请选择协议" style="width: 100%">
          <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
          <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
          <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
        </a-select>
      </a-form-item>

      <a-form-item v-if="formState.upstreamType === 'lb'" label="启用 TLS 加密" name="tls">
        <a-switch v-model:checked="formState.tls" />
      </a-form-item>
    </a-form>

    <template #extra>
      <a-space>
        <a-button @click="emit('close')">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">确认</a-button>
      </a-space>
    </template>
  </a-drawer>
</template>

<script lang="ts" setup>
import { computed, reactive, ref, watch } from 'vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import {
  routeFormToDef,
  type HostMatcherRaw,
  type RouteDefinitionDto,
  type RouteTimeoutConfig,
  type RouteView,
  type UiMatchItem,
} from '../../../utils/routeCodec';

const DIRECT_PREFIXES = ['http://', 'https://', 'h2c://', 'h2://', 'ws://', 'wss://'];

const props = withDefaults(
  defineProps<{
    open: boolean;
    isEdit: boolean;
    record: RouteView | null;
    services: Array<{ name: string; port?: number }>;
    domainOptions: Array<{ label: string; value: string }>;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: RouteDefinitionDto): void;
}>();

const formRef = ref();
const enableTimeout = ref(false);
const enableKeepalive = ref(false);

const formState = reactive({
  name: '',
  order: 0,
  domains: [] as string[],
  hostMatcher: null as HostMatcherRaw | null,
  paths: [''] as string[],
  methods: [] as string[],
  headers: [{ key: '', matchType: 'EQUAL', matchValue: '' }] as UiMatchItem[],
  queries: [{ key: '', matchType: 'EQUAL', matchValue: '' }] as UiMatchItem[],
  stripPrefix: null as number | null,
  stripIndex: null as number | null,
  timeout: {
    connect: null as number | null,
    read: null as number | null,
    write: null as number | null,
    idle: null as number | null,
    tcpKeepalive: {
      idle: null as number | null,
      interval: null as number | null,
      count: null as number | null,
    },
  },
  upstreamType: 'lb' as 'lb' | 'direct',
  serviceName: '',
  directHost: '',
  directProtocol: 'http://',
  scheme: 'http' as 'http' | 'h2' | 'websocket',
  tls: false,
});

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

const resetTimeout = () => {
  enableTimeout.value = false;
  enableKeepalive.value = false;
  formState.timeout = {
    connect: null,
    read: null,
    write: null,
    idle: null,
    tcpKeepalive: { idle: null, interval: null, count: null },
  };
};

watch(
  () => [props.open, props.isEdit, props.record] as const,
  ([isOpen, isEdit, record]) => {
    if (!isOpen) return;
    if (!isEdit || !record) {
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
      resetTimeout();
      formState.upstreamType = 'lb';
      formState.serviceName = '';
      formState.directHost = '';
      formState.directProtocol = 'http://';
      formState.scheme = 'http';
      formState.tls = false;
      return;
    }

    formState.name = record.name;
    formState.order = record.order ?? 0;
    formState.domains = record.domains ? [...record.domains] : [];
    formState.hostMatcher = record.hostMatcher ? JSON.parse(JSON.stringify(record.hostMatcher)) : null;
    formState.paths = record.paths?.length ? [...record.paths] : ['/'];
    formState.methods = record.methods ? [...record.methods] : [];
    formState.headers = record.headers?.length
      ? JSON.parse(JSON.stringify(record.headers))
      : [{ key: '', matchType: 'EQUAL', matchValue: '' }];
    formState.queries = record.queries?.length
      ? JSON.parse(JSON.stringify(record.queries))
      : [{ key: '', matchType: 'EQUAL', matchValue: '' }];
    formState.stripPrefix = record.stripPrefix ?? null;
    formState.stripIndex = record.stripIndex ?? null;

    if (record.timeout) {
      enableTimeout.value = !!(
        record.timeout.connect ||
        record.timeout.read ||
        record.timeout.write ||
        record.timeout.idle
      );
      enableKeepalive.value = !!(record.timeout.tcp_keepalive && record.timeout.tcp_keepalive.idle);
      formState.timeout = {
        connect: record.timeout.connect ?? null,
        read: record.timeout.read ?? null,
        write: record.timeout.write ?? null,
        idle: record.timeout.idle ?? null,
        tcpKeepalive: {
          idle: record.timeout.tcp_keepalive?.idle ?? null,
          interval: record.timeout.tcp_keepalive?.interval ?? null,
          count: record.timeout.tcp_keepalive?.count ?? null,
        },
      };
    } else {
      resetTimeout();
    }

    formState.upstreamType = record.upstreamType || 'lb';
    formState.serviceName = record.serviceName || '';
    const rawDirectHost = record.directHost || '';
    let protocol = 'http://';
    let host = rawDirectHost;
    for (const p of DIRECT_PREFIXES) {
      if (rawDirectHost.toLowerCase().startsWith(p)) {
        protocol = p;
        host = rawDirectHost.substring(p.length);
        break;
      }
    }
    formState.directProtocol = protocol;
    formState.directHost = host;
    formState.scheme = record.scheme || 'http';
    formState.tls = !!record.tls;
  },
  { immediate: true }
);

const buildTimeoutPayload = (): RouteTimeoutConfig | null => {
  const t = formState.timeout;
  const hasT = enableTimeout.value && (t.connect || t.read || t.write || t.idle);
  const hasK = enableKeepalive.value && t.tcpKeepalive.idle;
  if (!hasT && !hasK) return null;

  const res: RouteTimeoutConfig = {};
  if (enableTimeout.value) {
    if (t.connect != null) res.connect = t.connect;
    if (t.read != null) res.read = t.read;
    if (t.write != null) res.write = t.write;
    if (t.idle != null) res.idle = t.idle;
  }
  if (enableKeepalive.value) {
    res.tcp_keepalive = {};
    if (t.tcpKeepalive.idle != null) res.tcp_keepalive.idle = t.tcpKeepalive.idle;
    if (t.tcpKeepalive.interval != null) res.tcp_keepalive.interval = t.tcpKeepalive.interval;
    if (t.tcpKeepalive.count != null) res.tcp_keepalive.count = t.tcpKeepalive.count;
  }
  return res;
};

const handleSubmit = async () => {
  try {
    await formRef.value.validate();
  } catch {
    return;
  }

  let directHostVal = '';
  if (formState.upstreamType === 'direct') {
    let hostPart = (formState.directHost || '').trim();
    for (const p of DIRECT_PREFIXES) {
      if (hostPart.toLowerCase().startsWith(p)) {
        hostPart = hostPart.substring(p.length);
        break;
      }
    }
    formState.directHost = hostPart;
    directHostVal = formState.directProtocol + hostPart;
  }

  const payload = routeFormToDef({
    name: formState.name,
    order: formState.order,
    domains: formState.domains,
    hostMatcher: formState.hostMatcher,
    paths: formState.paths,
    methods: formState.methods,
    headers: formState.headers,
    queries: formState.queries,
    stripPrefix: formState.stripPrefix,
    stripIndex: formState.stripIndex,
    timeout: buildTimeoutPayload(),
    upstreamType: formState.upstreamType,
    serviceName: formState.serviceName,
    directHostVal,
    scheme: formState.scheme,
    tls: formState.tls,
  });

  emit('submit', payload);
};
</script>

<style scoped>
.factor-table {
  border: 1px solid #f0f0f0;
  border-radius: 6px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: #fafafa;
  padding: 8px 12px;
  font-weight: 500;
  font-size: 13px;
  border-bottom: 1px solid #f0f0f0;
  margin: 0 !important;
}

.factor-row {
  padding: 8px 12px;
  align-items: center;
  border-bottom: 1px solid #f5f5f5;
  margin: 0 !important;
}

.factor-row:last-child {
  border-bottom: none;
}

.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 13px;
  display: inline-flex;
  align-items: center;
}
</style>
