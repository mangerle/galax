<template>
  <AppDrawer
    ref="drawerRef"
    :title="isEdit ? '编辑路由' : '创建路由'"
    :width="640"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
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

      <a-form-item
        name="paths"
        label="匹配路径 (支持多路径 OR 匹配)"
        required
        :rules="[{ validator: validatePaths }]"
      >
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
          <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="formState.paths.push('')"
          >
            <template #icon><PlusOutlined /></template>
            路径
          </a-button>
        </div>
        <a-alert
          v-if="aliasPathHint"
          type="warning"
          show-icon
          style="margin-top: 8px"
          :message="aliasPathHint"
        />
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
          <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="formState.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
          >
            <template #icon><PlusOutlined /></template>
            参数
          </a-button>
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
          <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="formState.queries.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
          >
            <template #icon><PlusOutlined /></template>
            参数
          </a-button>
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

      <UpstreamTimeoutForm
        v-model:enabled="enableTimeout"
        v-model:keepalive-enabled="enableKeepalive"
        :model-value="formState.timeout"
        enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用服务级或全局默认配置"
      />

      <a-form-item label="目标服务类型">
        <a-radio-group v-model:value="formState.upstreamType">
          <a-radio value="lb">服务发现 (负载均衡)</a-radio>
          <a-radio value="direct">静态直连 (物理地址/外部域名)</a-radio>
          <a-radio value="static">静态站点 (本地静态资源)</a-radio>
        </a-radio-group>
      </a-form-item>

      <a-form-item
        v-if="formState.upstreamType === 'static'"
        label="静态站点"
        name="staticSiteName"
        required
        :rules="[{ required: true, message: '请选择静态站点' }]"
        tooltip="站点由「静态站点」管理页统一维护；静态响应不经过响应类插件，前置鉴权/限流等请求插件照常生效"
      >
        <a-select
          v-model:value="formState.staticSiteName"
          placeholder="请选择静态站点"
          style="width: 100%"
          :not-found-content="staticSites.length ? undefined : '暂无静态站点，请先到「静态站点」页面创建'"
        >
          <a-select-option v-for="site in staticSites" :key="site" :value="site">
            {{ site }}
          </a-select-option>
        </a-select>
      </a-form-item>

      <a-form-item
        v-if="formState.upstreamType === 'static'"
        label="静态站点挂载语义 (static_mount)"
        name="staticMount"
        tooltip="root（默认）：等价 Nginx root，文件路径为完整请求路径；alias：等价 Nginx alias，先自动裁剪匹配到的路由挂载前缀再映射到站点文件（例如路径 /test/** 时 /test 映射为站点根 /，/test/a.js 映射为 /a.js）。alias 会在 strip_prefix/strip_index 之前生效。"
      >
        <a-radio-group v-model:value="formState.staticMount">
          <a-radio value="root">Root 语义（完整请求路径映射）</a-radio>
          <a-radio value="alias">Alias 语义（自动裁剪挂载前缀）</a-radio>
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
            {{ svc.name }}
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
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">确认</a-button>
      </a-space>
    </template>
  </AppDrawer>

</template>

<script lang="ts" setup>
import { computed, reactive, ref, watch } from 'vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import UpstreamTimeoutForm, {
  createEmptyTimeoutForm,
  hydrateTimeoutForm,
  serializeTimeoutForm,
  type TimeoutFormModel,
} from '../../../components/UpstreamTimeoutForm.vue';
import {
  routeFormToDef,
  type HostMatcherRaw,
  type RouteDefinitionDto,
  type RouteView,
  type StaticMountMode,
  type UiMatchItem,
} from '../../../utils/routeCodec';

const DIRECT_PREFIXES = ['http://', 'https://', 'h2c://', 'h2://', 'ws://', 'wss://'];

const props = withDefaults(
  defineProps<{
    open: boolean;
    isEdit: boolean;
    record: RouteView | null;
    services: Array<{ name: string }>;
    staticSites: string[];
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
  timeout: createEmptyTimeoutForm() as TimeoutFormModel,
  upstreamType: 'lb' as 'lb' | 'direct' | 'static',
  serviceName: '',
  directHost: '',
  directProtocol: 'http://',
  staticSiteName: '',
  staticMount: 'root' as StaticMountMode,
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

const aliasPathHint = computed(() => {
  if (formState.upstreamType !== 'static' || formState.staticMount !== 'alias') {
    return '';
  }
  const paths = formState.paths.map((path) => path.trim()).filter((path) => path.length > 0);
  const exactPaths = paths.filter((path) => !path.endsWith('/**'));
  if (exactPaths.length === 0) {
    return '';
  }
  return `Alias 挂载建议将路径谓词写为 /前缀/**：当前 ${exactPaths.join('、')} 仅匹配精确路径，带尾斜杠或子路径请求（如 /test/、/test/a.js）不会命中该路由。`;
});

const validatePaths = (_: unknown, value: string[]): Promise<void> => {
  const validPaths = (value || []).map((p) => p.trim()).filter((p) => p.length > 0);
  if (validPaths.length === 0) {
    return Promise.reject('请至少填写一条非空匹配路径');
  }
  return Promise.resolve();
};

const resetTimeout = () => {
  const state = hydrateTimeoutForm(formState.timeout, null);
  enableTimeout.value = state.enabled;
  enableKeepalive.value = state.keepaliveEnabled;
};

const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => ({
  form: formState,
  enableTimeout: enableTimeout.value,
  enableKeepalive: enableKeepalive.value,
}));
const requestClose = () => {
  drawerRef.value?.requestClose();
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
      formState.staticSiteName = '';
      formState.staticMount = 'root';
      formState.scheme = 'http';
      formState.tls = false;
      resetBaseline();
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

    const timeoutState = hydrateTimeoutForm(formState.timeout, record.timeout);
    enableTimeout.value = timeoutState.enabled;
    enableKeepalive.value = timeoutState.keepaliveEnabled;

    formState.upstreamType = record.upstreamType || 'lb';
    formState.serviceName = record.serviceName || '';
    formState.staticSiteName = record.staticSiteName || '';
    formState.staticMount = record.staticMount || 'root';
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
    resetBaseline();
  },
  { immediate: true }
);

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
    timeout: serializeTimeoutForm(formState.timeout, enableTimeout.value, enableKeepalive.value) ?? null,
    upstreamType: formState.upstreamType,
    serviceName: formState.serviceName,
    directHostVal,
    staticSiteName: formState.staticSiteName,
    staticMount: formState.staticMount,
    scheme: formState.scheme,
    tls: formState.tls,
  });

  emit('submit', payload);
};
</script>

<style scoped>
.factor-table {
  overflow-x: auto;
  border: 1px solid var(--color-border);
  border-radius: 6px;
  margin-bottom: 8px;
}

.factor-header,
.factor-row {
  min-width: 520px;
}

.factor-header {
  background: var(--color-bg-subtle);
  padding: 8px 12px;
  font-weight: 500;
  font-size: 13px;
  border-bottom: 1px solid var(--color-border);
  margin: 0 !important;
}

.factor-row {
  padding: 8px 12px;
  align-items: center;
  border-bottom: 1px solid var(--color-bg-muted);
  margin: 0 !important;
}

.factor-row:last-child {
  border-bottom: none;
}

</style>
