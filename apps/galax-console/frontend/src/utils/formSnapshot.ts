/**
 * 将表单状态序列化为稳定快照字符串。
 *
 * 递归按对象键排序输出，确保字段声明顺序或 Vue 响应式代理差异不会造成误判脏值。
 */
export function serializeFormState(value: unknown): string {
  const serialized = JSON.stringify(value, (_key, item: unknown) => {
    if (item && typeof item === 'object' && !Array.isArray(item)) {
      const record = item as Record<string, unknown>;
      const sorted: Record<string, unknown> = {};
      for (const key of Object.keys(record).sort()) {
        sorted[key] = record[key];
      }
      return sorted;
    }
    return item;
  });
  return serialized ?? 'null';
}
