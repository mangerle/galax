import { theme as antdTheme } from 'ant-design-vue';

const FONT_FAMILY =
  "'Inter', -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, 'PingFang SC', 'Microsoft YaHei', sans-serif";

/**
 * 构建 Ant Design Vue 主题配置（云原生极简风）。
 *
 * 与 `tokens.css` / `themes.css` 保持同一套 Slate 中性色与 Cobalt 品牌色阶；
 * 深色模式复用 antd 的 darkAlgorithm 派生组件色阶，同时显式对齐容器表面色与边框。
 */
export function buildAntdTheme(isDark: boolean) {
  const algorithm = isDark ? antdTheme.darkAlgorithm : antdTheme.defaultAlgorithm;
  return {
    algorithm,
    token: {
      colorPrimary: isDark ? '#3b82f6' : '#2563eb',
      colorSuccess: '#10b981',
      colorWarning: '#f59e0b',
      colorError: '#ef4444',
      colorInfo: isDark ? '#3b82f6' : '#2563eb',
      borderRadius: 8,
      wireframe: false,
      fontFamily: FONT_FAMILY,
      ...(isDark
        ? {
            colorBgLayout: '#090d16',
            colorBgContainer: '#111827',
            colorBgElevated: '#161f30',
            colorBorder: '#1f2937',
            colorBorderSecondary: '#1f2937',
          }
        : {
            colorBgLayout: '#f8fafc',
            colorBgContainer: '#ffffff',
            colorBgElevated: '#ffffff',
            colorBorder: '#e2e8f0',
            colorBorderSecondary: '#e2e8f0',
          }),
    },
    components: {
      Layout: {
        headerBg: 'transparent',
        siderBg: 'transparent',
        bodyBg: 'transparent',
      },
      Menu: {
        itemBorderRadius: 8,
        itemMarginInline: 8,
        itemHeight: 38,
        itemSelectedBg: isDark ? 'rgba(59, 130, 246, 0.16)' : 'rgba(37, 99, 235, 0.09)',
        itemSelectedColor: isDark ? '#60a5fa' : '#2563eb',
      },
      Table: {
        headerBg: isDark ? '#151e2e' : '#f8fafc',
        headerColor: isDark ? '#94a3b8' : '#64748b',
        headerSplitColor: 'transparent',
        rowHoverBg: isDark ? 'rgba(248, 250, 252, 0.045)' : '#f8fafc',
        cellPaddingBlockMD: 11,
        cellPaddingInlineMD: 14,
        fontSize: 14,
      },
      Card: {
        borderRadiusLG: 12,
        paddingLG: 20,
      },
      Button: {
        controlHeight: 34,
        fontWeight: 500,
      },
      Input: {
        controlHeight: 34,
      },
      Select: {
        controlHeight: 34,
      },
      Modal: {
        borderRadiusLG: 12,
      },
    },
  };
}
