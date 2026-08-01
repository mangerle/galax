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
  Col,
  ConfigProvider,
  Descriptions,
  Divider,
  Drawer,
  Dropdown,
  Empty,
  Form,
  Input,
  Layout,
  Menu,
  Modal,
  Popconfirm,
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
  Col,
  ConfigProvider,
  Descriptions,
  DescriptionsItem: Descriptions.Item,
  Divider,
  Drawer,
  Dropdown,
  Empty,
  Form,
  FormItem: Form.Item,
  Input,
  InputNumber: Input.Number,
  InputPassword: Input.Password,
  Layout,
  LayoutContent: Layout.Content,
  LayoutHeader: Layout.Header,
  LayoutSider: Layout.Sider,
  Menu,
  MenuItem: Menu.Item,
  Modal,
  Popconfirm,
  Radio,
  RadioButton: Radio.Button,
  RadioGroup: Radio.Group,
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
  TypographyText: Typography.Text,
};
for (const [name, comp] of Object.entries(components)) {
  app.component(name, comp);
}

app.mount('#app');
