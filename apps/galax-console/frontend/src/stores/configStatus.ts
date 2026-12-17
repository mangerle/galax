import { defineStore } from 'pinia';
import { ref } from 'vue';
import { systemApi } from '../api/console';
import type { ConfigStatusReport } from '../types/console';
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
  let inflight: Promise<void> | null = null;

  async function refresh(): Promise<void> {
    if (inflight) {
      return inflight;
    }
    inflight = (async () => {
      try {
        report.value = await systemApi.getConfigStatus();
        queryError.value = '';
      } catch (error) {
        report.value = null;
        queryError.value = getErrorMessage(error, '节点配置生效状态查询失败');
      } finally {
        loaded.value = true;
        inflight = null;
      }
    })();
    return inflight;
  }

  function reset(): void {
    report.value = null;
    queryError.value = '';
    loaded.value = false;
    inflight = null;
  }

  return { report, queryError, loaded, refresh, reset };
});
