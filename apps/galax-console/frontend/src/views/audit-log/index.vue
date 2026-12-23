<template>
  <div>
    <PageHeader
      title="审计日志"
      description="记录控制台认证登录、账号权限与网关配置变更轨迹，默认保留 90 天"
    />

    <FilterBar
      :refresh-loading="loading"
      @search="applyAndFetch"
      @reset="handleReset"
      @refresh="reload"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyAndFetch">
        <a-form-item label="操作人">
          <a-input
            v-model:value="filterState.username"
            placeholder="精确匹配用户名"
            allow-clear
            @pressEnter="applyAndFetch"
          />
        </a-form-item>
        <a-form-item label="操作类型">
          <a-select
            v-model:value="filterState.action"
            placeholder="全部类型"
            allow-clear
            :options="AUDIT_ACTION_OPTIONS"
            @change="applyAndFetch"
          />
        </a-form-item>
        <a-form-item label="HTTP 方法">
          <a-select
            v-model:value="filterState.method"
            placeholder="全部方法"
            allow-clear
            :options="AUDIT_METHOD_OPTIONS"
            @change="applyAndFetch"
          />
        </a-form-item>
        <a-form-item label="执行结果">
          <a-select
            v-model:value="filterState.status"
            placeholder="全部结果"
            allow-clear
            :options="AUDIT_STATUS_OPTIONS"
            @change="applyAndFetch"
          />
        </a-form-item>
        <a-form-item label="时间范围">
          <a-select
            v-model:value="filterState.timeRange"
            :options="AUDIT_TIME_RANGE_OPTIONS"
            @change="applyAndFetch"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <ResourceListShell
      :loading="loading"
      :load-error="loadError"
      :raw-count="entries.length"
      :count="entries.length"
      unit="条日志"
      :extra="hasMore ? '仍有更早记录可加载' : '已显示当前筛选下全部记录'"
      :filters="activeFilters"
      :skeleton-columns="columns.length"
      :skeleton-rows="6"
      @retry="reload"
      @remove-filter="handleRemoveFilter"
      @clear-filters="handleReset"
    >
      <a-table
        :columns="columns"
        :data-source="entries"
        :loading="loading"
        row-key="id"
        size="middle"
        table-layout="fixed"
        :pagination="false"
      >
        <template #emptyText>
          <TableEmptyState
            :title="activeFilters.length > 0 ? '未找到匹配的审计日志' : '暂无审计日志记录'"
            :description="
              activeFilters.length > 0
                ? '可尝试放宽时间范围或清除部分筛选条件。'
                : '发生登录、账号管理或网关配置变更后将自动记录。'
            "
            :action-text="activeFilters.length > 0 ? '重置筛选' : '刷新'"
            @action="activeFilters.length > 0 ? handleReset() : reload()"
          />
        </template>

        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'createdAt'">
            <EllipsisText :text="formatDateTimeSeconds(record.createdAt)" mono />
          </template>
          <template v-else-if="column.key === 'username'">
            <EllipsisText :text="record.username || '-'" mono />
          </template>
          <template v-else-if="column.key === 'action'">
            <StatusTag :tone="formatAuditAction(record.action).tone" truncate>
              {{ formatAuditAction(record.action).label }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'request'">
            <div class="request-cell">
              <StatusTag :tone="auditMethodTone(record.method)">{{ record.method }}</StatusTag>
              <EllipsisText :text="record.path" mono />
            </div>
          </template>
          <template v-else-if="column.key === 'statusCode'">
            <StatusTag :tone="auditStatusMeta(record.statusCode).tone">
              {{ record.statusCode }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'detail'">
            <EllipsisText :text="record.detail || '-'" />
          </template>
          <template v-else-if="column.key === 'ops'">
            <a-button type="link" size="small" class="action-link" @click="openDetail(record)">
              详情
            </a-button>
          </template>
        </template>
      </a-table>

      <div v-if="entries.length > 0" class="cursor-pagination">
        <span class="cursor-hint">按记录 ID 倒序游标分页</span>
        <a-button
          v-if="hasMore"
          :loading="loadingMore"
          @click="loadMore"
        >
          加载更早记录
        </a-button>
        <span v-else class="cursor-end">已到达末尾</span>
      </div>
    </ResourceListShell>

    <AuditDetailDrawer
      :open="detailOpen"
      :entry="selectedEntry"
      @close="detailOpen = false"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { auditApi } from '../../api/console';
import type {
  AuditLogEntry,
  AuditLogFilterState,
  AuditStatusFilter,
  AuditTimeRangePreset,
} from '../../types/console';
import {
  AUDIT_ACTION_OPTIONS,
  AUDIT_METHOD_OPTIONS,
  AUDIT_STATUS_OPTIONS,
  AUDIT_TIME_RANGE_OPTIONS,
  auditMethodTone,
  auditStatusMeta,
  buildAuditQueryParams,
  formatAuditAction,
  nextAuditBeforeId,
} from '../../utils/auditLog';
import { formatDateTimeSeconds } from '../../utils/dateFormat';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { getErrorMessage } from '../../utils/request';
import FilterBar from '../../components/FilterBar.vue';
import PageHeader from '../../components/PageHeader.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ResourceListShell, { type ActiveFilterChip } from '../../components/ResourceListShell.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import AuditDetailDrawer from './components/AuditDetailDrawer.vue';

const PAGE_SIZE = 50;
const route = useRoute();
const router = useRouter();

function parseStatus(raw: string | undefined): AuditStatusFilter | undefined {
  return raw === 'success' || raw === 'failed' ? raw : undefined;
}

function parseTimeRange(raw: string | undefined): AuditTimeRangePreset {
  if (raw === '1h' || raw === '24h' || raw === '7d' || raw === '30d') {
    return raw;
  }
  return 'all';
}

const filterState = reactive<AuditLogFilterState>({
  username: readQueryString(route.query, 'username'),
  action: readQueryOptionalString(route.query, 'action'),
  method: readQueryOptionalString(route.query, 'method'),
  status: parseStatus(readQueryOptionalString(route.query, 'status')),
  timeRange: parseTimeRange(readQueryOptionalString(route.query, 'range')),
});

const appliedFilter = ref<AuditLogFilterState>({ ...filterState });
const entries = ref<AuditLogEntry[]>([]);
const hasMore = ref(false);
const loading = ref(false);
const loadingMore = ref(false);
const loadError = ref('');
const detailOpen = ref(false);
const selectedEntry = ref<AuditLogEntry | null>(null);
let activeRequestSeq = 0;

const columns = [
  { title: '操作时间', key: 'createdAt', width: 170 },
  { title: '操作人', key: 'username', width: 120 },
  { title: '操作类型', key: 'action', width: 170 },
  { title: '请求', key: 'request' },
  { title: '状态码', key: 'statusCode', width: 90 },
  { title: '详情', key: 'detail', width: 180 },
  { title: '操作', key: 'ops', width: 80 },
];

const activeFilters = computed<ActiveFilterChip[]>(() => {
  const chips: ActiveFilterChip[] = [];
  const f = appliedFilter.value;
  if (f.username.trim()) {
    chips.push({ id: 'username', label: '操作人', value: f.username.trim() });
  }
  if (f.action) {
    const label =
      AUDIT_ACTION_OPTIONS.find((item) => item.value === f.action)?.label ?? f.action;
    chips.push({ id: 'action', label: '操作类型', value: label });
  }
  if (f.method) {
    chips.push({ id: 'method', label: '方法', value: f.method });
  }
  if (f.status) {
    const label =
      AUDIT_STATUS_OPTIONS.find((item) => item.value === f.status)?.label ?? f.status;
    chips.push({ id: 'status', label: '结果', value: label });
  }
  if (f.timeRange !== 'all') {
    const label =
      AUDIT_TIME_RANGE_OPTIONS.find((item) => item.value === f.timeRange)?.label ?? f.timeRange;
    chips.push({ id: 'timeRange', label: '时间范围', value: label });
  }
  return chips;
});

function syncFilterToQuery(): void {
  const nextQuery: Record<string, string | undefined> = { ...route.query } as Record<
    string,
    string | undefined
  >;
  nextQuery.username = filterState.username.trim() || undefined;
  nextQuery.action = filterState.action || undefined;
  nextQuery.method = filterState.method || undefined;
  nextQuery.status = filterState.status || undefined;
  nextQuery.range = filterState.timeRange === 'all' ? undefined : filterState.timeRange;
  void router.replace({ query: nextQuery });
}

async function fetchPage(append: boolean): Promise<void> {
  const seq = ++activeRequestSeq;
  if (append) {
    loadingMore.value = true;
  } else {
    loading.value = true;
    loadError.value = '';
  }
  try {
    const beforeId = append ? nextAuditBeforeId(entries.value) : undefined;
    const nowSecs = Math.floor(Date.now() / 1000);
    const params = buildAuditQueryParams(appliedFilter.value, nowSecs, PAGE_SIZE + 1, beforeId);
    const rows = await auditApi.list(params);
    if (seq !== activeRequestSeq) {
      return;
    }
    const more = rows.length > PAGE_SIZE;
    const pageRows = more ? rows.slice(0, PAGE_SIZE) : rows;
    hasMore.value = more;
    if (append) {
      const seen = new Set(entries.value.map((item) => item.id));
      entries.value = [...entries.value, ...pageRows.filter((item) => !seen.has(item.id))];
    } else {
      entries.value = pageRows;
    }
  } catch (error) {
    if (seq !== activeRequestSeq) {
      return;
    }
    const text = getErrorMessage(error, '加载审计日志失败');
    if (append) {
      message.error(text);
    } else {
      loadError.value = text;
    }
  } finally {
    if (seq === activeRequestSeq) {
      loading.value = false;
      loadingMore.value = false;
    }
  }
}

function reload(): void {
  void fetchPage(false);
}

function applyAndFetch(): void {
  appliedFilter.value = { ...filterState };
  syncFilterToQuery();
  void fetchPage(false);
}

function loadMore(): void {
  if (!hasMore.value || loadingMore.value) {
    return;
  }
  void fetchPage(true);
}

function handleRemoveFilter(id: string): void {
  if (id === 'username') filterState.username = '';
  if (id === 'action') filterState.action = undefined;
  if (id === 'method') filterState.method = undefined;
  if (id === 'status') filterState.status = undefined;
  if (id === 'timeRange') filterState.timeRange = 'all';
  applyAndFetch();
}

function handleReset(): void {
  filterState.username = '';
  filterState.action = undefined;
  filterState.method = undefined;
  filterState.status = undefined;
  filterState.timeRange = 'all';
  applyAndFetch();
}

function openDetail(entry: AuditLogEntry): void {
  selectedEntry.value = entry;
  detailOpen.value = true;
}

onMounted(() => {
  reload();
});
</script>

<style scoped>
.request-cell {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  min-width: 0;
}

.cursor-pagination {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--space-3) var(--space-1);
}

.cursor-hint,
.cursor-end {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}
</style>
