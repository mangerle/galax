import { computed, ref, type ComputedRef } from 'vue';
import { serializeFormState } from '../utils/formSnapshot';

export interface FormDirtyState {
  isDirty: ComputedRef<boolean>;
  resetBaseline: () => void;
}

/**
 * 追踪表单相对初始化基线的脏状态。
 *
 * 在表单回填完成（打开抽屉/加载记录）后调用 `resetBaseline` 建立基线，
 * 用户后续修改任意字段时 `isDirty` 变为 true，供抽屉关闭确认与提交保护复用。
 */
export function useFormDirty<T>(source: () => T): FormDirtyState {
  const baseline = ref<string | null>(null);
  const isDirty = computed(
    () => baseline.value !== null && serializeFormState(source()) !== baseline.value
  );
  const resetBaseline = () => {
    baseline.value = serializeFormState(source());
  };
  return { isDirty, resetBaseline };
}
