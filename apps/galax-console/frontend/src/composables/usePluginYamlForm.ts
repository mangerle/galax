import { getCurrentScope, onScopeDispose, watch } from 'vue';
import * as jsYaml from 'js-yaml';

export interface PluginYamlFormOptions {
  /** 从外部 YAML 对象同步到本地表单状态；当原始 YAML 为空时 `isEmpty` 为 true */
  fromObject: (obj: Record<string, unknown>, isEmpty: boolean) => void;
  /** 从本地表单状态构建受管字段对象 */
  toObject: () => Record<string, unknown>;
  /**
   * 本表单管理的顶层字段名集合。
   * 写回 YAML 时仅更新受管字段，原 YAML 中未被本表单覆盖的高级/扩展字段自动保留，
   * 防止用户在表单视图修改配置时静默擦除 YAML 视图中写入的后端合法参数。
   */
  managedKeys?: readonly string[];
  /** 当外部 YAML 为空且完成初始化后，是否立即将默认表单值写回给父组件（默认 true） */
  emitOnEmpty?: boolean;
}

const SYNC_THROTTLE_MS = 120;

/**
 * 插件配置表单与 YAML 文本双向同步底座。
 *
 * 设计原理：
 * 1. 通过 `lastEmittedYaml` 屏蔽自身 `emit` 引发的 `props.modelValue` 回显，
 *    彻底根治添加空行时被 `watch -> syncYamlToForm` 瞬间抹除的自触发回环缺陷。
 * 2. 通过 `preservedUnknownFields` 缓存非受管顶层字段，在写回时自动合并，
 *    避免前端表单字段滞后于后端插件配置时造成配置静默丢失。
 * 3. `syncFormToYaml` 采用前缘立即 + 尾缘合并的节流策略：首次修改立即写回，
 *    连续输入期间的多次调用合并为一次 YAML 序列化，降低按键级 dump 开销。
 */
export function usePluginYamlForm(
  getModelValue: () => string,
  emitModelValue: (yaml: string) => void,
  options: PluginYamlFormOptions
) {
  const managedSet = options.managedKeys ? new Set(options.managedKeys) : null;
  let lastEmittedYaml: string | null = null;
  let preservedUnknownFields: Record<string, unknown> = {};
  let throttleTimer: ReturnType<typeof setTimeout> | null = null;
  let trailingPending = false;

  const parseYamlObject = (raw: string): Record<string, unknown> | null => {
    try {
      const parsed = jsYaml.load(raw);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        return parsed as Record<string, unknown>;
      }
      return {};
    } catch {
      return null;
    }
  };

  const emitCurrentYaml = () => {
    const nextManaged = options.toObject();
    const merged: Record<string, unknown> = {
      ...preservedUnknownFields,
      ...nextManaged,
    };
    const dumped = Object.keys(merged).length > 0 ? jsYaml.dump(merged) : '';
    lastEmittedYaml = dumped;
    emitModelValue(dumped);
  };

  const syncFormToYaml = () => {
    if (throttleTimer !== null) {
      trailingPending = true;
      return;
    }
    emitCurrentYaml();
    throttleTimer = setTimeout(() => {
      throttleTimer = null;
      if (trailingPending) {
        trailingPending = false;
        emitCurrentYaml();
      }
    }, SYNC_THROTTLE_MS);
  };

  if (getCurrentScope()) {
    onScopeDispose(() => {
      if (throttleTimer !== null) {
        clearTimeout(throttleTimer);
        throttleTimer = null;
      }
      if (trailingPending) {
        trailingPending = false;
        emitCurrentYaml();
      }
    });
  }

  watch(
    getModelValue,
    (val) => {
      if (lastEmittedYaml !== null && val === lastEmittedYaml) {
        return;
      }
      if (!val || !val.trim()) {
        preservedUnknownFields = {};
        options.fromObject({}, true);
        if (options.emitOnEmpty !== false) {
          syncFormToYaml();
        }
        return;
      }
      const parsed = parseYamlObject(val);
      if (!parsed) {
        // YAML 语法暂不合法时保持当前表单态，避免用户输入过程中表单被清空
        return;
      }
      if (managedSet) {
        const extras: Record<string, unknown> = {};
        for (const [key, value] of Object.entries(parsed)) {
          if (!managedSet.has(key)) {
            extras[key] = value;
          }
        }
        preservedUnknownFields = extras;
      } else {
        preservedUnknownFields = {};
      }
      options.fromObject(parsed, false);
    },
    { immediate: true }
  );

  return {
    syncFormToYaml,
  };
}
