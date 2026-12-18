/**
 * 列表表格统一序号列：跨分页按“当前页起始偏移 + 行索引”连续编号（1、2、3...）。
 * 宽度使用百分比，随容器宽度自适应，避免固定像素在窄视口下撑出横向滚动条。
 */
export const TABLE_SEQ_COLUMN = {
  title: '序号',
  key: 'seq',
  width: '6%',
  align: 'center' as const,
  className: 'col-seq',
};

/** 列表表格统一分页配置，避免各页面重复声明同一份分页参数。 */
export const DEFAULT_TABLE_PAGINATION = {
  defaultPageSize: 20,
  showSizeChanger: true,
  pageSizeOptions: ['10', '20', '50', '100'],
  hideOnSinglePage: false,
  showTotal: (total: number, range: [number, number]) =>
    `第 ${range[0]}-${range[1]} 条 / 共 ${total} 条`,
};

/** 根据分页状态与页内行索引计算全局序号（从 1 开始），分页切换后保持连续。 */
export function resolveRowNumber(
  pagination: { current?: number; pageSize?: number } | undefined,
  index: number
): number {
  const current = Math.max(1, Math.trunc(pagination?.current ?? 1));
  const pageSize = Math.max(1, Math.trunc(pagination?.pageSize ?? DEFAULT_TABLE_PAGINATION.defaultPageSize));
  return (current - 1) * pageSize + index + 1;
}
