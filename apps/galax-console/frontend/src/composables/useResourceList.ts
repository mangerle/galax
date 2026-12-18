import { ref, type Ref } from 'vue';
import { getErrorMessage } from '../utils/request';
import { isNoOnlineNodeError } from '../utils/runtimeErrors';
import { useNodeChangeRefresh } from './useNodeChangeRefresh';

export interface ResourceListOptions<T> {
  /** 拉取列表数据（返回 null/undefined 视作空列表） */
  fetchList: () => Promise<T[] | null | undefined>;
  /** 加载失败时的兜底中文提示 */
  errorMessage: string;
  /** 是否在运行态节点切换时自动重新加载，默认 false */
  nodeAware?: boolean;
}

export interface ResourceListState<T> {
  loading: Ref<boolean>;
  loadError: Ref<string>;
  noOnlineNode: Ref<boolean>;
  items: Ref<T[]>;
  load: () => Promise<void>;
}

/**
 * 列表资源加载状态封装：统一 loading、错误态与空列表兜底。
 *
 * 通过 `useNodeChangeRefresh` 支持运行态节点切换后局部刷新，保留页面筛选与滚动位置。
 */
export function useResourceList<T>(options: ResourceListOptions<T>): ResourceListState<T> {
  const loading = ref(false);
  const loadError = ref('');
  const noOnlineNode = ref(false);
  const items = ref([]) as Ref<T[]>;

  async function load(): Promise<void> {
    loading.value = true;
    loadError.value = '';
    noOnlineNode.value = false;
    try {
      items.value = (await options.fetchList()) || [];
    } catch (error) {
      if (isNoOnlineNodeError(error)) {
        noOnlineNode.value = true;
      } else {
        loadError.value = getErrorMessage(error, options.errorMessage);
      }
    } finally {
      loading.value = false;
    }
  }

  if (options.nodeAware) {
    useNodeChangeRefresh(load);
  }

  return { loading, loadError, noOnlineNode, items, load };
}
