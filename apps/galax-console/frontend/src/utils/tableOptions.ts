/** 列表表格统一分页配置，避免各页面重复声明同一份分页参数。 */
export const DEFAULT_TABLE_PAGINATION = {
  defaultPageSize: 20,
  showSizeChanger: true,
  pageSizeOptions: ['10', '20', '50', '100'],
  hideOnSinglePage: false,
  showTotal: (total: number, range: [number, number]) =>
    `第 ${range[0]}-${range[1]} 条 / 共 ${total} 条`,
};
