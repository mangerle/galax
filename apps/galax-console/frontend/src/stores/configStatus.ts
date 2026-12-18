import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { systemApi } from '../api/console';
import type { ConfigStatusReport } from '../types/console';
import {
  buildNodeStatusLines,
  configAlertLevel,
  configShortState,
  configSummaryMessage,
} from '../utils/configStatus';
import { createConfigStatusCoordinator } from '../utils/configStatusCoordinator';
import { isNoOnlineNodeError } from '../utils/runtimeErrors';
import { getErrorMessage } from '../utils/request';

/**
 * 节点配置生效状态共享存储。
 *
 * 布局层统一按固定节奏轮询（避免多个页面各自轮询造成节点扇出），顶部状态指示器与
 * 异常告警横幅共享同一份快照；同一时刻只允许一个在途查询，防止慢响应叠加。
 */
export const useConfigStatusStore = defineStore('configStatus', () => {
  const report = ref<ConfigStatusReport | null>(null);
  const queryError = ref('');
  const loaded = ref(false);
  const coordinator = createConfigStatusCoordinator(
    async () => {
      try {
        return await systemApi.getConfigStatus();
      } catch (error) {
        if (isNoOnlineNodeError(error)) {
          return { nodes: [] };
        }
        throw error;
      }
    },
    getErrorMessage,
    {
      setReport: (next) => {
        report.value = next;
      },
      setQueryError: (message) => {
        queryError.value = message;
      },
      setLoaded: (next) => {
        loaded.value = next;
      },
    }
  );

  function refresh(): Promise<void> {
    return coordinator.refresh();
  }

  function reset(): void {
    coordinator.reset();
  }

  const alertLevel = computed(() => configAlertLevel(report.value, queryError.value));
  const summaryMessage = computed(() => configSummaryMessage(report.value, queryError.value));
  const shortState = computed(() => configShortState(report.value, queryError.value));
  const statusLines = computed(() => buildNodeStatusLines(report.value, queryError.value));

  return {
    report,
    queryError,
    loaded,
    alertLevel,
    summaryMessage,
    shortState,
    statusLines,
    refresh,
    reset,
  };
});
