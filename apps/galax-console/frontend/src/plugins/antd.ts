import type { App, Component } from 'vue';
import {
  Alert,
  Avatar,
  Badge,
  Button,
  Card,
  Checkbox,
  CheckboxGroup,
  Col,
  ConfigProvider,
  DatePicker,
  Descriptions,
  Divider,
  Drawer,
  Dropdown,
  Empty,
  Form,
  Input,
  InputNumber,
  Layout,
  Menu,
  Modal,
  Popconfirm,
  Popover,
  Radio,
  Row,
  Select,
  Slider,
  Space,
  Spin,
  Switch,
  Table,
  Tabs,
  Tag,
  TimePicker,
  Tooltip,
  Typography,
} from 'ant-design-vue';
import { ANTD_COMPONENT_KEYS, type AntdComponentKey } from './antdRegistry';

/**
 * 按需注册的 Ant Design Vue 组件映射表。
 *
 * 使用 `Record<AntdComponentKey, Component>` 让 TypeScript 在构建期强制校验清单无遗漏、
 * 无多余项；配合 `tests/antdComponents.test.ts` 校验模板使用的 `<a-*>` 标签全部覆盖。
 */
export const antdComponents: Record<AntdComponentKey, Component> = {
  Alert,
  Avatar,
  Badge,
  Button,
  Card,
  CardMeta: Card.Meta,
  Checkbox,
  CheckboxGroup,
  Col,
  ConfigProvider,
  DatePicker,
  Descriptions,
  DescriptionsItem: Descriptions.Item,
  Divider,
  Drawer,
  Dropdown,
  Empty,
  Form,
  FormItem: Form.Item,
  Input,
  InputNumber,
  InputPassword: Input.Password,
  Layout,
  LayoutContent: Layout.Content,
  LayoutHeader: Layout.Header,
  LayoutSider: Layout.Sider,
  Menu,
  MenuDivider: Menu.Divider,
  MenuItem: Menu.Item,
  Modal,
  Popconfirm,
  Popover,
  Radio,
  RadioButton: Radio.Button,
  RadioGroup: Radio.Group,
  RangePicker: DatePicker.RangePicker,
  Row,
  Select,
  SelectOption: Select.Option,
  Slider,
  Space,
  Spin,
  Switch,
  Table,
  TabPane: Tabs.TabPane,
  Tabs,
  Tag,
  Textarea: Input.TextArea,
  TimePicker,
  Tooltip,
  TypographyText: Typography.Text,
};

/**
 * 将按需组件统一以 `A<Key>`（Pascal 名）注册到 Vue 应用。
 *
 * Vue 模板解析 kebab-case `<a-checkbox-group>` 时尝试的组件名为 `ACheckboxGroup`，
 * 与 `A${key}` 一一对应；迭代固定键清单保证注册范围与映射表类型约束一致。
 */
export function registerAntdComponents(app: App): void {
  for (const key of ANTD_COMPONENT_KEYS) {
    app.component(`A${key}`, antdComponents[key]);
  }
}
