import type { ConfigStatusReport } from './configStatusTypes.ts';

/** 配置状态协调器需要写回的外部状态槽（由 Pinia ref 响应式承载）。 */
export interface ConfigStatusSink {
  setReport(report: ConfigStatusReport | null): void;
  setQueryError(message: string): void;
  setLoaded(loaded: boolean): void;
}

/** 配置状态查询协调器：统一管理单飞请求与重置代际守卫。 */
export interface ConfigStatusCoordinator {
  refresh(): Promise<void>;
  reset(): void;
}

/**
 * 创建配置状态查询协调器。
 *
 * 通过代际计数丢弃重置前仍在途的响应，防止账号切换/登出后旧账户投影结果回写新会话；
 * 同一代际内只保留一个在途请求，避免慢响应叠加造成节点扇出。
 */
export function createConfigStatusCoordinator(
  load: () => Promise<ConfigStatusReport>,
  describeError: (error: unknown, fallback: string) => string,
  sink: ConfigStatusSink
): ConfigStatusCoordinator {
  let inflight: Promise<void> | null = null;
  let generation = 0;

  const refresh = (): Promise<void> => {
    if (inflight) {
      return inflight;
    }
    const requestGeneration = generation;
    const request = (async () => {
      try {
        // 通过微任务调用加载器，确保同步抛错也发生在 inflight 赋值之后，避免完成后锁死后续刷新。
        const next = await Promise.resolve().then(load);
        if (requestGeneration !== generation) {
          return;
        }
        sink.setReport(next);
        sink.setQueryError('');
      } catch (error) {
        if (requestGeneration !== generation) {
          return;
        }
        sink.setReport(null);
        sink.setQueryError(describeError(error, '节点配置生效状态查询失败'));
      } finally {
        if (requestGeneration === generation) {
          sink.setLoaded(true);
          inflight = null;
        }
      }
    })();
    inflight = request;
    return request;
  };

  const reset = (): void => {
    generation += 1;
    inflight = null;
    sink.setReport(null);
    sink.setQueryError('');
    sink.setLoaded(false);
  };

  return { refresh, reset };
}
