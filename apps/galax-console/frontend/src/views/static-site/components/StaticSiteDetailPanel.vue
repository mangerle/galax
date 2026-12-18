<template>
  <a-form layout="vertical" class="readonly-form">
    <FormSection title="基础配置" description="站点标识、根目录与默认入口">
      <a-form-item label="站点 ID">
        <span class="readonly-value mono-text">{{ record.id }}</span>
      </a-form-item>
      <a-form-item label="站点根目录 (root)">
        <span class="readonly-value mono-text">{{ record.root }}</span>
      </a-form-item>
      <a-row :gutter="16">
        <a-col :xs="24" :sm="12">
          <a-form-item label="默认首页文件 (index)">
            <span class="readonly-value mono-text">{{ record.index || '-' }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="自定义 404 页面 (可选)">
            <span class="readonly-value mono-text">
              {{ record.not_found || '未配置（返回标准 JSON 404）' }}
            </span>
          </a-form-item>
        </a-col>
      </a-row>
      <a-form-item label="SPA 历史路由回退 (spa_fallback)">
        <StatusTag :tone="record.spa_fallback ? 'success' : 'neutral'" :dot="record.spa_fallback">
          {{ record.spa_fallback ? '已开启' : '未开启' }}
        </StatusTag>
      </a-form-item>
      <a-form-item label="预压缩编码 (precompressed)">
        <a-space v-if="record.precompressed?.length" size="small" wrap>
          <StatusTag
            v-for="encoding in record.precompressed"
            :key="encoding"
            tone="primary"
            class="mono-text"
          >
            {{ encoding }}
          </StatusTag>
        </a-space>
        <span v-else class="readonly-value muted-text">未启用</span>
      </a-form-item>
    </FormSection>

    <FormSection title="缓存与响应头规则" description="Cache-Control 前缀匹配与附加响应头">
      <a-form-item label="Cache-Control 规则 (cache_control)">
        <a-table
          v-if="cacheRules.length > 0"
          :dataSource="cacheRules"
          :columns="cacheRuleColumns"
          :pagination="false"
          :row-key="rowIndexKey"
          :scroll="{ x: 520 }"
          size="small"
          bordered
        >
          <template #bodyCell="{ column, record: rule }">
            <template v-if="column.key === 'prefix'">
              <span class="mono-text">{{ rule.prefix || '（全部路径）' }}</span>
            </template>
            <template v-else-if="column.key === 'value'">
              <span class="mono-text">{{ rule.value }}</span>
            </template>
          </template>
        </a-table>
        <span v-else class="readonly-value muted-text">暂无缓存规则</span>
      </a-form-item>

      <a-form-item label="附加响应头 (headers)">
        <a-table
          v-if="headerEntries.length > 0"
          :dataSource="headerEntries"
          :columns="headerColumns"
          :pagination="false"
          :row-key="rowIndexKey"
          :scroll="{ x: 520 }"
          size="small"
          bordered
        >
          <template #bodyCell="{ column, record: header }">
            <template v-if="column.key === 'name'">
              <span class="mono-text">{{ header.name }}</span>
            </template>
            <template v-else-if="column.key === 'value'">
              <span class="mono-text">{{ header.value }}</span>
            </template>
          </template>
        </a-table>
        <span v-else class="readonly-value muted-text">暂无附加响应头</span>
      </a-form-item>
    </FormSection>
  </a-form>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import type { StaticSiteConfig } from '../../../types/console';
import FormSection from '../../../components/FormSection.vue';
import StatusTag from '../../../components/StatusTag.vue';

const props = defineProps<{
  record: StaticSiteConfig;
}>();

const cacheRuleColumns = [
  { title: '路径前缀', dataIndex: 'prefix', key: 'prefix', width: 200 },
  { title: 'Cache-Control 值', dataIndex: 'value', key: 'value' },
];

const headerColumns = [
  { title: 'Header 名称', dataIndex: 'name', key: 'name', width: 220 },
  { title: 'Header 值', dataIndex: 'value', key: 'value' },
];

const cacheRules = computed(() =>
  (props.record.cache_control ?? []).filter((rule) => rule.prefix || rule.value)
);

const headerEntries = computed(() =>
  Object.entries(props.record.headers ?? {}).map(([name, value]) => ({ name, value }))
);

function rowIndexKey(_record: unknown, index?: number): string {
  return String(index ?? 0);
}
</script>
