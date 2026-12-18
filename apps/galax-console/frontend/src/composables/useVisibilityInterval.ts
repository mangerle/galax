import { onMounted, onUnmounted } from 'vue';

/**
 * 页面可见时才运行的定时轮询任务。
 *
 * 标签页隐藏时暂停定时器，恢复可见时立即执行一次任务并重新调度，
 * 避免后台标签页持续请求网关节点造成无谓扇出。
 */
export function useVisibilityInterval(task: () => void | Promise<void>, intervalMs: number): void {
  let timer: ReturnType<typeof setInterval> | null = null;

  function stop(): void {
    if (timer !== null) {
      clearInterval(timer);
      timer = null;
    }
  }

  function start(): void {
    stop();
    if (document.hidden) {
      return;
    }
    timer = setInterval(() => {
      void task();
    }, intervalMs);
  }

  function handleVisibilityChange(): void {
    if (document.hidden) {
      stop();
      return;
    }
    void task();
    start();
  }

  onMounted(() => {
    start();
    document.addEventListener('visibilitychange', handleVisibilityChange);
  });

  onUnmounted(() => {
    stop();
    document.removeEventListener('visibilitychange', handleVisibilityChange);
  });
}
