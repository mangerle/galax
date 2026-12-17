import { createApp } from 'vue';
import App from './App.vue';
import router from './router';
import { createPinia } from 'pinia';
import 'ant-design-vue/dist/reset.css';
import './styles/global.css';
import { registerAntdComponents } from './plugins/antd';

const app = createApp(App);
app.use(createPinia());
app.use(router);
// 按需注册 Ant Design Vue 组件（键清单与模板静态校验见 plugins/antdRegistry.ts 与对应测试）。
registerAntdComponents(app);

app.mount('#app');
