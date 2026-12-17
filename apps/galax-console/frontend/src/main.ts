import { createApp } from 'vue';
import App from './App.vue';
import router from './router';
import { createPinia } from 'pinia';
// 按需注册组件(不再 app.use(Antd) 全量引入):tree-shaking 只打包用到的组件,
// 显著减小首屏 bundle(antd 全量约 1.3MB → 按需约 300-400KB)。
// 新增模板组件时,需同步在此注册,否则模板中的 <a-xxx> 无法解析。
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
  Typography,
} from 'ant-design-vue';
import 'ant-design-vue/dist/reset.css';


const app = createApp(App);
app.use(createPinia());
app.use(router);

// 注册组件:模板统一使用 kebab-case(<a-button>),此处注册 Pascal 名供解析。
const components: Record<string, any> = {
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
  TypographyText: Typography.Text,

};
// 注册名带 A 前缀:模板统一使用 kebab-case(<a-button>),Vue 解析时依次尝试
// name / camelize(name) / capitalize(camelize(name)) —— <a-button> 解析为 "AButton",
// 不带前缀注册会全部解析失败,页面渲染为原始标签(布局全乱)。
for (const [name, comp] of Object.entries(components)) {
  app.component(`A${name}`, comp);
}

app.mount('#app');
