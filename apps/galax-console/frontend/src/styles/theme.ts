import { theme as antdTheme } from 'ant-design-vue';

const FONT_FAMILY =
  "-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, 'Helvetica Neue', Arial, 'PingFang SC', 'Microsoft YaHei', sans-serif";

/**
 * 构建 Ant Design Vue 主题配置。
 *
 * 与 `global.css` 中的 CSS 变量保持同一套语义色与表面层级；
 * 深色模式复用 antd 的 darkAlgorithm 派生组件色阶，同时显式对齐容器表面色。
 */
export function buildAntdTheme(isDark: boolean) {
  const algorithm = isDark ? antdTheme.darkAlgorithm : antdTheme.defaultAlgorithm;
  return {
    algorithm,
    token: {
      colorPrimary: '#1677ff',
      colorSuccess: '#52c41a',
      colorWarning: '#fa8c16',
      colorError: '#ff4d4f',
      colorInfo: '#1677ff',
      borderRadius: 8,
      wireframe: false,
      fontFamily: FONT_FAMILY,
      ...(isDark
        ? {
            colorBgLayout: '#0d1117',
            colorBgContainer: '#161b22',
            colorBgElevated: '#1c2128',
            colorBorder: '#30363d',
            colorBorderSecondary: '#30363d',
          }
        : {
            colorBgLayout: '#f5f7fa',
            colorBgContainer: '#ffffff',
            colorBgElevated: '#ffffff',
            colorBorderSecondary: '#f0f0f0',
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
        itemHeight: 40,
      },
      Table: {
        headerBg: isDark ? '#1c2128' : '#fafafa',
        headerColor: isDark ? '#8b949e' : 'rgba(0, 0, 0, 0.5)',
        headerSplitColor: 'transparent',
        rowHoverBg: isDark ? '#1f2630' : '#f7f9fc',
        cellPaddingBlockMD: 12,
        cellPaddingInlineMD: 12,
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
      Modal: {
        borderRadiusLG: 12,
      },
    },
  };
}
