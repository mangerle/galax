import { ref, type Ref } from 'vue';
import { message } from 'ant-design-vue';
import { getErrorMessage } from '../utils/request';
import { useConfigStatusStore } from '../stores/configStatus';

export interface MutationActionOptions {
  /** 执行具体的写操作请求 */
  action: () => Promise<unknown>;
  /** 成功提示文案 */
  successMessage: string;
  /** 失败兜底文案 */
  errorMessage: string;
  /** 成功后的收尾动作（刷新列表、关闭抽屉等） */
  onSuccess?: () => void | Promise<void>;
  /** 写操作是否影响网关动态配置，成功后刷新顶部配置生效状态 */
  refreshConfigStatus?: boolean;
}

export interface MutationFeedbackState {
  submitting: Ref<boolean>;
  /** 执行一次受保护的写操作，返回是否成功 */
  runAction: (options: MutationActionOptions) => Promise<boolean>;
}

/**
 * 统一写操作反馈：防重复提交、成功/失败提示与配置生效状态刷新收口。
 *
 * 页面写操作不再各自拼接 try/catch/finally 与配置状态刷新，保证反馈与状态同步一致。
 */
export function useMutationFeedback(): MutationFeedbackState {
  const submitting = ref(false);
  const configStatusStore = useConfigStatusStore();

  async function runAction(options: MutationActionOptions): Promise<boolean> {
    if (submitting.value) {
      return false;
    }
    submitting.value = true;
    try {
      await options.action();
      message.success(options.successMessage);
      await options.onSuccess?.();
      if (options.refreshConfigStatus) {
        void configStatusStore.refresh();
      }
      return true;
    } catch (error) {
      message.error(getErrorMessage(error, options.errorMessage));
      return false;
    } finally {
      submitting.value = false;
    }
  }

  return { submitting, runAction };
}
