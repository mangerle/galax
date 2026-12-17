/**
 * Ant Design Vue 按需注册组件键清单（不含 `A` 前缀）。
 *
 * 模板统一使用 kebab-case（如 `<a-checkbox-group>` 对应键 `CheckboxGroup`），
 * `main.ts` 统一注册为 `A<Key>`。该清单由纯 TS 模块导出，供组件注册与模板静态校验测试
 * 共同消费，避免手工清单与模板实际使用脱节。
 */
export const ANTD_COMPONENT_KEYS = [
  'Alert',
  'Avatar',
  'Badge',
  'Button',
  'Card',
  'CardMeta',
  'Checkbox',
  'CheckboxGroup',
  'Col',
  'ConfigProvider',
  'DatePicker',
  'Descriptions',
  'DescriptionsItem',
  'Divider',
  'Drawer',
  'Dropdown',
  'Empty',
  'Form',
  'FormItem',
  'Input',
  'InputNumber',
  'InputPassword',
  'Layout',
  'LayoutContent',
  'LayoutHeader',
  'LayoutSider',
  'Menu',
  'MenuDivider',
  'MenuItem',
  'Modal',
  'Popconfirm',
  'Popover',
  'Radio',
  'RadioButton',
  'RadioGroup',
  'RangePicker',
  'Row',
  'Select',
  'SelectOption',
  'Slider',
  'Space',
  'Spin',
  'Switch',
  'Table',
  'TabPane',
  'Tabs',
  'Tag',
  'Textarea',
  'TimePicker',
  'Tooltip',
  'TypographyText',
] as const;

/** Ant Design Vue 注册组件键联合类型。 */
export type AntdComponentKey = (typeof ANTD_COMPONENT_KEYS)[number];
