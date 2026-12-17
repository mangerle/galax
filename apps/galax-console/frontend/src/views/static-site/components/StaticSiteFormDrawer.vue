<template>
  <AppDrawer
    ref="drawerRef"
    :open="open"
    :title="mode === 'add' ? '新增静态站点' : '编辑静态站点'"
    :width="740"
    :dirty="isDirty"
    :submitting="submitting"
    @close="emit('close')"
  >
    <a-form
      ref="formRef"
      :model="formState"
      :rules="formRules"
      layout="vertical"
      scroll-to-first-error
    >
      <a-form-item
        name="id"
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
        name="root"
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
        <a-col :xs="24" :sm="12">
          <a-form-item name="index" label="默认首页文件 (index)" required>
            <a-input v-model:value="formState.index" placeholder="index.html" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item
            name="notFound"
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
        name="cacheRules"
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
          <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="formState.cacheRules.push({ prefix: '', value: '' })"
          >
            <template #icon><PlusOutlined /></template>
            添加缓存规则
          </a-button>
        </div>
      </a-form-item>

      <a-form-item
        name="headerRows"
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
          <a-button
            type="dashed"
            block
            class="add-rule-button"
            @click="formState.headerRows.push({ name: '', value: '' })"
          >
            <template #icon><PlusOutlined /></template>
            添加响应头
          </a-button>
        </div>
      </a-form-item>
    </a-form>

    <template #extra>
      <a-space>
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">
          保存配置
        </a-button>
      </a-space>
    </template>
  </AppDrawer>
</template>

<script setup lang="ts">
import { ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import type { StaticSiteConfig } from '../../../types/console';
import {
  PRECOMPRESSED_OPTIONS,
  buildStaticSitePayload,
  createEmptyStaticSiteForm,
  hydrateStaticSiteForm,
  validateStaticSiteCacheRules,
  validateStaticSiteHeaderRows,
  validateStaticSiteId,
  validateStaticSiteIndex,
  validateStaticSiteNotFound,
  validateStaticSiteRoot,
  type CacheRuleRow,
  type HeaderRow,
  type StaticSiteFormState,
} from './staticSiteForm';

const precompressedOptions = PRECOMPRESSED_OPTIONS;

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

const formRef = ref();
const formState = ref<StaticSiteFormState>(createEmptyStaticSiteForm());
const toRuleResult = (error: string | null) =>
  error ? Promise.reject(new Error(error)) : Promise.resolve();
const formRules = {
  id: [
    {
      trigger: 'blur',
      validator: (_rule: unknown, value?: string) =>
        toRuleResult(validateStaticSiteId(value ?? '')),
    },
  ],
  root: [
    {
      trigger: 'blur',
      validator: (_rule: unknown, value?: string) =>
        toRuleResult(validateStaticSiteRoot(value ?? '')),
    },
  ],
  index: [
    {
      trigger: 'blur',
      validator: (_rule: unknown, value?: string) =>
        toRuleResult(validateStaticSiteIndex(value ?? '')),
    },
  ],
  notFound: [
    {
      trigger: 'blur',
      validator: (_rule: unknown, value?: string) =>
        toRuleResult(validateStaticSiteNotFound(value ?? '')),
    },
  ],
  cacheRules: [
    {
      trigger: 'change',
      validator: (_rule: unknown, value?: CacheRuleRow[]) =>
        toRuleResult(validateStaticSiteCacheRules(value ?? [])),
    },
  ],
  headerRows: [
    {
      trigger: 'change',
      validator: (_rule: unknown, value?: HeaderRow[]) =>
        toRuleResult(validateStaticSiteHeaderRows(value ?? [])),
    },
  ],
};
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState.value);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    if (mode === 'add' || !record) {
      formState.value = createEmptyStaticSiteForm();
      resetBaseline();
      return;
    }
    formState.value = hydrateStaticSiteForm(record);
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
  const result = buildStaticSitePayload(formState.value);
  if (!result.ok) {
    message.warning(result.warning);
    return;
  }
  emit('submit', result.payload);
};
</script>

<style scoped>
.rule-table {
  border: 1px solid var(--color-border);
  border-radius: 6px;
  overflow-x: auto;
}

.rule-header,
.rule-row {
  min-width: 560px;
}

.rule-header {
  background: var(--color-bg-subtle);
  padding: 8px 12px;
  font-weight: 500;
  font-size: 13px;
  border-bottom: 1px solid var(--color-border);
  margin: 0 !important;
}

.rule-row {
  padding: 8px 12px;
  align-items: center;
  border-bottom: 1px solid var(--color-bg-muted);
  margin: 0 !important;
}

.rule-row:last-child {
  border-bottom: none;
}

</style>
