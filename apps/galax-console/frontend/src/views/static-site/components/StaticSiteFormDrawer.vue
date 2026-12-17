<template>
  <a-drawer
    :open="open"
    :title="mode === 'add' ? '新增静态站点' : '编辑静态站点'"
    width="740"
    @close="emit('close')"
  >
    <a-form layout="vertical">
      <a-form-item
        label="站点 ID"
        required
        tooltip="路由通过 static://<站点 ID> 引用该站点，创建后不可修改"
      >
        <a-input
          v-model:value="formState.id"
          placeholder="唯一标识，如 web / admin-console"
          :disabled="mode === 'edit'"
        />
      </a-form-item>

      <a-form-item
        label="站点根目录 (root)"
        required
        tooltip="磁盘目录路径，相对路径按网关进程当前工作目录解析；发布新版本时修改 root 并保存即可热切换；不得为文件系统根目录 /"
      >
        <a-input
          v-model:value="formState.root"
          placeholder="如 /var/www/frontend/dist 或 ./dist"
        />
      </a-form-item>

      <a-row :gutter="16">
        <a-col :span="12">
          <a-form-item label="默认首页文件 (index)" required>
            <a-input v-model:value="formState.index" placeholder="index.html" />
          </a-form-item>
        </a-col>
        <a-col :span="12">
          <a-form-item
            label="自定义 404 页面 (可选)"
            tooltip="相对于站点根目录的文件路径；留空时返回标准 JSON 404 响应"
          >
            <a-input v-model:value="formState.notFound" placeholder="如 404.html" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item
        label="SPA 历史路由回退 (spa_fallback)"
        tooltip="未命中的无扩展名路径或 Accept 含 text/html 的请求回退到默认首页；缺失的 .js 等资源仍返回 404"
      >
        <a-switch v-model:checked="formState.spaFallback" />
      </a-form-item>

      <a-form-item
        label="预压缩编码 (precompressed)"
        tooltip="按声明顺序选择客户端可接受且磁盘存在的 .br / .gz 变体，响应自动附带 Vary: Accept-Encoding；下方固定为 br 优先于 gzip"
      >
        <a-checkbox-group
          v-model:value="formState.precompressed"
          :options="precompressedOptions"
        />
      </a-form-item>

      <a-form-item
        label="Cache-Control 规则 (cache_control)"
        tooltip="按请求路径（不含前导斜杠）前缀匹配，首个命中生效；空前缀可作为兜底规则匹配全部文件"
      >
        <div class="rule-table">
          <a-row class="rule-header" :gutter="8">
            <a-col :span="8">路径前缀</a-col>
            <a-col :span="13">Cache-Control 值</a-col>
            <a-col :span="3" style="text-align: center">操作</a-col>
          </a-row>
          <a-row
            v-for="(rule, index) in formState.cacheRules"
            :key="index"
            class="rule-row"
            :gutter="8"
          >
            <a-col :span="8">
              <a-input v-model:value="rule.prefix" placeholder="如 assets/，留空匹配全部" />
            </a-col>
            <a-col :span="13">
              <a-input
                v-model:value="rule.value"
                placeholder="如 public, max-age=31536000, immutable"
              />
            </a-col>
            <a-col :span="3" style="text-align: center">
              <a-button
                type="link"
                danger
                :disabled="formState.cacheRules.length === 1"
                style="padding: 0"
                @click="formState.cacheRules.splice(index, 1)"
              >
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </a-col>
          </a-row>
        </div>
        <div style="margin-top: 8px">
          <span class="add-rule-btn" @click="formState.cacheRules.push({ prefix: '', value: '' })">
            <PlusOutlined style="margin-right: 4px" />添加缓存规则
          </span>
        </div>
      </a-form-item>

      <a-form-item
        label="附加响应头 (headers)"
        tooltip="为所有静态响应附加自定义响应头；Content-Length/Content-Type/ETag/Cache-Control 等框架控制头禁止覆盖"
      >
        <div class="rule-table">
          <a-row class="rule-header" :gutter="8">
            <a-col :span="10">Header 名称</a-col>
            <a-col :span="11">Header 值</a-col>
            <a-col :span="3" style="text-align: center">操作</a-col>
          </a-row>
          <a-row
            v-for="(header, index) in formState.headerRows"
            :key="index"
            class="rule-row"
            :gutter="8"
          >
            <a-col :span="10">
              <a-input v-model:value="header.name" placeholder="如 X-Content-Type-Options" />
            </a-col>
            <a-col :span="11">
              <a-input v-model:value="header.value" placeholder="如 nosniff" />
            </a-col>
            <a-col :span="3" style="text-align: center">
              <a-button
                type="link"
                danger
                :disabled="formState.headerRows.length === 1"
                style="padding: 0"
                @click="formState.headerRows.splice(index, 1)"
              >
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </a-col>
          </a-row>
        </div>
        <div style="margin-top: 8px">
          <span class="add-rule-btn" @click="formState.headerRows.push({ name: '', value: '' })">
            <PlusOutlined style="margin-right: 4px" />添加响应头
          </span>
        </div>
      </a-form-item>
    </a-form>

    <template #extra>
      <a-space>
        <a-button @click="emit('close')">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">
          保存配置
        </a-button>
      </a-space>
    </template>
  </a-drawer>
</template>

<script setup lang="ts">
import { ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import type {
  PrecompressedEncoding,
  StaticCacheRule,
  StaticSiteConfig,
} from '../../../types/console';

interface CacheRuleRow {
  prefix: string;
  value: string;
}

interface HeaderRow {
  name: string;
  value: string;
}

interface StaticSiteFormState {
  id: string;
  root: string;
  index: string;
  spaFallback: boolean;
  precompressed: PrecompressedEncoding[];
  cacheRules: CacheRuleRow[];
  headerRows: HeaderRow[];
  notFound: string;
}

const precompressedOptions: Array<{ label: string; value: PrecompressedEncoding }> = [
  { label: 'br (Brotli，对应 .br 文件)', value: 'br' },
  { label: 'gzip (对应 .gz 文件)', value: 'gzip' },
];

const props = withDefaults(
  defineProps<{
    open: boolean;
    mode: 'add' | 'edit';
    record: StaticSiteConfig | null;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: StaticSiteConfig): void;
}>();

function createEmptyForm(): StaticSiteFormState {
  return {
    id: '',
    root: '',
    index: 'index.html',
    spaFallback: false,
    precompressed: [],
    cacheRules: [{ prefix: '', value: '' }],
    headerRows: [{ name: '', value: '' }],
    notFound: '',
  };
}

function hydrateForm(record: StaticSiteConfig): StaticSiteFormState {
  const cacheRules = (record.cache_control ?? []).map((rule) => ({
    prefix: rule.prefix ?? '',
    value: rule.value ?? '',
  }));
  const headerEntries = Object.entries(record.headers ?? {});
  return {
    id: record.id ?? '',
    root: record.root ?? '',
    index: record.index || 'index.html',
    spaFallback: record.spa_fallback === true,
    precompressed: [...(record.precompressed ?? [])],
    cacheRules: cacheRules.length ? cacheRules : [{ prefix: '', value: '' }],
    headerRows: headerEntries.length
      ? headerEntries.map(([name, value]) => ({ name, value }))
      : [{ name: '', value: '' }],
    notFound: record.not_found ?? '',
  };
}

function validateRelativePath(label: string, value: string): string | null {
  const trimmed = value.trim();
  if (!trimmed) return `${label}不能为空`;
  if (trimmed.startsWith('/') || trimmed.includes('\\')) {
    return `${label}必须是相对站点根目录的路径，且不得包含反斜杠`;
  }
  const segments = trimmed.split('/');
  if (segments.some((segment) => segment === '' || segment === '.' || segment === '..')) {
    return `${label}不得包含空路径段、. 或 ..`;
  }
  return null;
}

function buildCacheRules(
  rows: CacheRuleRow[]
): { rules: StaticCacheRule[] } | { error: string } {
  const rules: StaticCacheRule[] = [];
  for (let index = 0; index < rows.length; index += 1) {
    const prefix = rows[index].prefix.trim();
    const value = rows[index].value.trim();
    if (!prefix && !value) continue;
    if (!value) {
      return { error: `第 ${index + 1} 条缓存规则的 Cache-Control 值不能为空` };
    }
    const badPrefix =
      prefix.startsWith('/') ||
      prefix.includes('\\') ||
      prefix.split('/').some((segment) => segment === '.' || segment === '..');
    if (badPrefix) {
      return {
        error: `第 ${index + 1} 条缓存规则的路径前缀必须以相对路径书写，不得以 / 开头或包含点段`,
      };
    }
    rules.push({ prefix, value });
  }
  return { rules };
}

function buildHeaders(rows: HeaderRow[]): { headers: Record<string, string> } | { error: string } {
  const headers: Record<string, string> = {};
  for (let index = 0; index < rows.length; index += 1) {
    const name = rows[index].name.trim();
    const value = rows[index].value.trim();
    if (!name && !value) continue;
    if (!name) {
      return { error: `第 ${index + 1} 条响应头的名称不能为空` };
    }
    headers[name] = value;
  }
  return { headers };
}

function buildPayload(state: StaticSiteFormState): StaticSiteConfig | null {
  const id = state.id.trim();
  if (!id) {
    message.warning('请输入站点 ID');
    return null;
  }
  if (!/^[A-Za-z0-9_.-]+$/.test(id)) {
    message.warning('站点 ID 仅支持字母、数字、下划线、中划线和点');
    return null;
  }
  const root = state.root.trim();
  if (!root) {
    message.warning('请输入站点根目录');
    return null;
  }
  if (root === '/') {
    message.warning('站点根目录不能是文件系统根目录 /');
    return null;
  }
  const indexError = validateRelativePath('默认首页文件', state.index);
  if (indexError) {
    message.warning(indexError);
    return null;
  }
  const notFound = state.notFound.trim();
  if (notFound) {
    const notFoundError = validateRelativePath('自定义 404 页面', notFound);
    if (notFoundError) {
      message.warning(notFoundError);
      return null;
    }
  }
  const cacheResult = buildCacheRules(state.cacheRules);
  if ('error' in cacheResult) {
    message.warning(cacheResult.error);
    return null;
  }
  const headerResult = buildHeaders(state.headerRows);
  if ('error' in headerResult) {
    message.warning(headerResult.error);
    return null;
  }
  const payload: StaticSiteConfig = {
    id,
    root,
    index: state.index.trim(),
    spa_fallback: state.spaFallback,
    precompressed: Array.from(new Set(state.precompressed)),
    cache_control: cacheResult.rules,
    headers: headerResult.headers,
  };
  if (notFound) payload.not_found = notFound;
  return payload;
}

const formState = ref<StaticSiteFormState>(createEmptyForm());

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    if (mode === 'add' || !record) {
      formState.value = createEmptyForm();
      return;
    }
    formState.value = hydrateForm(record);
  },
  { immediate: true }
);

const handleSubmit = () => {
  const payload = buildPayload(formState.value);
  if (!payload) return;
  emit('submit', payload);
};
</script>

<style scoped>
.rule-table {
  border: 1px solid #f0f0f0;
  border-radius: 6px;
  overflow: hidden;
}

.rule-header {
  background: #fafafa;
  padding: 8px 12px;
  font-weight: 500;
  font-size: 13px;
  border-bottom: 1px solid #f0f0f0;
  margin: 0 !important;
}

.rule-row {
  padding: 8px 12px;
  align-items: center;
  border-bottom: 1px solid #f5f5f5;
  margin: 0 !important;
}

.rule-row:last-child {
  border-bottom: none;
}

.add-rule-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 13px;
  display: inline-flex;
  align-items: center;
}
</style>
