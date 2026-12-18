import { watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { useListFilter, type ListFilterState } from './useListFilter';
import { readQueryPositiveInt } from '../utils/queryParams';
import { DEFAULT_TABLE_PAGINATION } from '../utils/tableOptions';

export interface ListQueryCodec<T extends object> {
  /** 从路由 query 解析筛选条件 */
  decode: (query: Record<string, unknown>) => Partial<T>;
  /** 将筛选条件编码为路由 query 片段 */
  encode: (filter: T) => Record<string, string | string[] | undefined>;
  /** 本筛选器管理的 query 字段 */
  keys: readonly string[];
}

export interface SyncedListFilterOptions<T extends object> {
  initial: T;
  codec: ListQueryCodec<T>;
  debounceMs?: number;
}

/**
 * 与路由 query 双向同步的列表筛选与分页状态。
 *
 * 筛选条件与页码写入 URL，刷新、分享及浏览器前进后退均能恢复列表状态；
 * 自身写入导致的 route 变化通过 hydrate 静默回填，不触发二次写入。
 */
export function useSyncedListFilter<T extends object>(
  options: SyncedListFilterOptions<T>
): ListFilterState<T> {
  const route = useRoute();
  const router = useRouter();
  const { initial, codec } = options;
  const query = route.query as Record<string, unknown>;
  const initialFilter = { ...initial, ...codec.decode(query) } as T;
  const initialPage = readQueryPositiveInt(query, 'page', 1);
  const initialPageSize = readQueryPositiveInt(
    query,
    'pageSize',
    DEFAULT_TABLE_PAGINATION.defaultPageSize
  );
  const managedKeys = [...codec.keys, 'page', 'pageSize'];

  const state = useListFilter<T>(initial, {
    initialState: initialFilter,
    debounceMs: options.debounceMs,
    initialPage,
    initialPageSize,
    onChange: (filter, pagination) => {
      const encoded = codec.encode(filter);
      const nextQuery: Record<string, string | string[]> = {};
      for (const [key, value] of Object.entries(encoded)) {
        if (value === undefined || value === '') continue;
        if (Array.isArray(value)) {
          if (value.length > 0) nextQuery[key] = value;
        } else {
          nextQuery[key] = value;
        }
      }
      if (pagination.page > 1) {
        nextQuery.page = String(pagination.page);
      }
      if (pagination.pageSize !== DEFAULT_TABLE_PAGINATION.defaultPageSize) {
        nextQuery.pageSize = String(pagination.pageSize);
      }
      const merged: Record<string, unknown> = { ...route.query, ...nextQuery };
      for (const key of managedKeys) {
        if (!(key in nextQuery)) {
          delete merged[key];
        }
      }
      void router.replace({ query: merged as Record<string, string | string[]> });
    },
  });

  watch(
    () => route.fullPath,
    () => {
      const currentQuery = route.query as Record<string, unknown>;
      const nextFilter = { ...initial, ...codec.decode(currentQuery) } as T;
      state.hydrate(nextFilter, {
        page: readQueryPositiveInt(currentQuery, 'page', 1),
        pageSize: readQueryPositiveInt(
          currentQuery,
          'pageSize',
          DEFAULT_TABLE_PAGINATION.defaultPageSize
        ),
      });
    }
  );

  return state;
}
