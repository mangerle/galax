import {
  computed,
  getCurrentScope,
  onScopeDispose,
  reactive,
  ref,
  type ComputedRef,
  type Ref,
} from 'vue';
import { DEFAULT_TABLE_PAGINATION } from '../utils/tableOptions.ts';

function cloneFilterValue<T>(value: T): T {
  if (Array.isArray(value)) {
    return value.map((item) => cloneFilterValue(item)) as T;
  }
  if (value && typeof value === 'object') {
    const result: Record<string, unknown> = {};
    for (const [key, item] of Object.entries(value as Record<string, unknown>)) {
      result[key] = cloneFilterValue(item);
    }
    return result as T;
  }
  return value;
}

export interface ListPaginationState {
  page: number;
  pageSize: number;
}

export interface ListPaginationConfig {
  defaultPageSize: number;
  showSizeChanger: boolean;
  pageSizeOptions: string[];
  hideOnSinglePage: boolean;
  showTotal: (total: number, range: [number, number]) => string;
  current: number;
  pageSize: number;
  onChange: (page: number, size: number) => void;
}

export interface UseListFilterOptions<T extends object> {
  /** 文本输入实时筛选防抖毫秒数，默认 250；0 表示不防抖 */
  debounceMs?: number;
  /** 初始草稿与生效快照（默认等于 initial），用于从 URL 恢复时保持 reset 基线为默认值 */
  initialState?: T;
  initialPage?: number;
  initialPageSize?: number;
  /** 筛选生效或分页变化时回调，供 URL 同步等外部逻辑消费 */
  onChange?: (filter: T, pagination: ListPaginationState) => void;
}

export interface ListFilterState<T extends object> {
  /** 筛选表单编辑中的草稿状态 */
  draft: T;
  /** 点击查询或防抖后生效的筛选快照，列表基于它做 computed 过滤 */
  applied: Ref<T>;
  /** 立即应用当前草稿筛选条件并回到第一页 */
  apply: () => void;
  /** 防抖应用当前草稿筛选条件，用于文本输入实时筛选 */
  scheduleApply: () => void;
  /** 清空草稿并立即重置筛选结果与页码 */
  reset: () => void;
  /** 从外部状态（如浏览器前进后退）回填筛选与分页，不触发 onChange */
  hydrate: (filter: T, pagination?: Partial<ListPaginationState>) => void;
  /** 局部修改已生效筛选条件（如移除单个摘要标签），回到第一页并触发 onChange */
  patchApplied: (patch: Partial<T>) => void;
  currentPage: Ref<number>;
  pageSize: Ref<number>;
  pagination: ComputedRef<ListPaginationConfig>;
}

/**
 * 受控列表筛选与分页状态：区分编辑草稿与生效快照。
 *
 * 文本输入使用 `scheduleApply` 做前缘防抖实时筛选，下拉选择与重置使用 `apply/reset`
 * 立即生效；列表派生数据统一使用 computed，并通过 `onChange` 将状态同步到 URL。
 */
export function useListFilter<T extends object>(
  initial: T,
  options: UseListFilterOptions<T> = {}
): ListFilterState<T> {
  const debounceMs = options.debounceMs ?? 250;
  const initialSnapshot = cloneFilterValue(initial);
  const startState = options.initialState
    ? ({ ...cloneFilterValue(initialSnapshot), ...cloneFilterValue(options.initialState) } as T)
    : cloneFilterValue(initialSnapshot);
  const draft = reactive(cloneFilterValue(startState)) as T;
  const applied = ref(cloneFilterValue(startState)) as Ref<T>;
  const currentPage = ref(options.initialPage ?? 1);
  const pageSize = ref(options.initialPageSize ?? DEFAULT_TABLE_PAGINATION.defaultPageSize);
  let timer: ReturnType<typeof setTimeout> | null = null;

  function cancelPending(): void {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function emitChange(): void {
    options.onChange?.(cloneFilterValue(applied.value), {
      page: currentPage.value,
      pageSize: pageSize.value,
    });
  }

  function apply(): void {
    cancelPending();
    applied.value = cloneFilterValue(draft);
    currentPage.value = 1;
    emitChange();
  }

  function scheduleApply(): void {
    if (debounceMs <= 0) {
      apply();
      return;
    }
    cancelPending();
    timer = setTimeout(() => {
      timer = null;
      apply();
    }, debounceMs);
  }

  function reset(): void {
    cancelPending();
    Object.assign(draft, cloneFilterValue(initialSnapshot));
    applied.value = cloneFilterValue(initialSnapshot);
    currentPage.value = 1;
    emitChange();
  }

  function hydrate(filter: T, pagination?: Partial<ListPaginationState>): void {
    cancelPending();
    const nextFilter = {
      ...cloneFilterValue(initialSnapshot),
      ...cloneFilterValue(filter),
    } as T;
    Object.assign(draft, cloneFilterValue(nextFilter));
    applied.value = nextFilter;
    if (pagination?.page != null) {
      currentPage.value = Math.max(1, Math.trunc(pagination.page));
    }
    if (pagination?.pageSize != null) {
      pageSize.value = Math.max(1, Math.trunc(pagination.pageSize));
    }
  }

  function patchApplied(patch: Partial<T>): void {
    cancelPending();
    Object.assign(draft, cloneFilterValue(patch));
    applied.value = cloneFilterValue(draft);
    currentPage.value = 1;
    emitChange();
  }

  const pagination = computed<ListPaginationConfig>(() => ({
    ...DEFAULT_TABLE_PAGINATION,
    current: currentPage.value,
    pageSize: pageSize.value,
    onChange: (page: number, size: number) => {
      currentPage.value = Math.max(1, Math.trunc(page));
      pageSize.value = Math.max(1, Math.trunc(size));
      emitChange();
    },
  }));

  if (getCurrentScope()) {
    onScopeDispose(cancelPending);
  }

  return {
    draft,
    applied,
    apply,
    scheduleApply,
    reset,
    hydrate,
    patchApplied,
    currentPage,
    pageSize,
    pagination,
  };
}
