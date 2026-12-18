import { computed, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { readQueryPositiveInt } from '../utils/queryParams';
import { DEFAULT_TABLE_PAGINATION } from '../utils/tableOptions';

/** 与路由 query 同步的表格分页状态（适用于无筛选器的列表页）。 */
export function useTablePaginationQuery() {
  const route = useRoute();
  const router = useRouter();
  const query = route.query as Record<string, unknown>;
  const currentPage = ref(readQueryPositiveInt(query, 'page', 1));
  const pageSize = ref(
    readQueryPositiveInt(query, 'pageSize', DEFAULT_TABLE_PAGINATION.defaultPageSize)
  );

  function syncQuery(): void {
    const nextQuery: Record<string, unknown> = { ...route.query };
    if (currentPage.value > 1) {
      nextQuery.page = String(currentPage.value);
    } else {
      delete nextQuery.page;
    }
    if (pageSize.value !== DEFAULT_TABLE_PAGINATION.defaultPageSize) {
      nextQuery.pageSize = String(pageSize.value);
    } else {
      delete nextQuery.pageSize;
    }
    void router.replace({ query: nextQuery as Record<string, string | string[]> });
  }

  const pagination = computed(() => ({
    ...DEFAULT_TABLE_PAGINATION,
    current: currentPage.value,
    pageSize: pageSize.value,
    onChange: (page: number, size: number) => {
      currentPage.value = Math.max(1, Math.trunc(page));
      pageSize.value = Math.max(1, Math.trunc(size));
      syncQuery();
    },
  }));

  watch(
    () => route.fullPath,
    () => {
      const currentQuery = route.query as Record<string, unknown>;
      currentPage.value = readQueryPositiveInt(currentQuery, 'page', 1);
      pageSize.value = readQueryPositiveInt(
        currentQuery,
        'pageSize',
        DEFAULT_TABLE_PAGINATION.defaultPageSize
      );
    }
  );

  return { pagination };
}
