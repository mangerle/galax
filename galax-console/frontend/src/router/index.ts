import { createRouter, createWebHistory } from 'vue-router';
import type { RouteRecordRaw } from 'vue-router';
import Layout from '../views/layout/index.vue';

const routes: RouteRecordRaw[] = [
  {
    path: '/login',
    name: 'Login',
    component: () => import('../views/login/index.vue'),
    meta: { title: '登录' }
  },
  {
    path: '/',
    component: Layout,
    redirect: '/dashboard',
    children: [
      {
        path: 'dashboard',
        name: 'Dashboard',
        component: () => import('../views/dashboard/index.vue'),
        meta: { title: '监控面板', icon: 'DashboardOutlined' }
      },
      {
        path: 'service',
        name: 'ServiceList',
        component: () => import('../views/service/index.vue'),
        meta: { title: '服务列表', icon: 'UnorderedListOutlined' }
      },
      {
        path: 'discovery',
        name: 'DiscoverySources',
        component: () => import('../views/discovery/index.vue'),
        meta: { title: '服务来源', icon: 'CloudServerOutlined' }
      },
      {
        path: 'route',
        name: 'RouteConfig',
        component: () => import('../views/route/index.vue'),
        meta: { title: '路由配置', icon: 'DeploymentUnitOutlined' }
      },
      {
        path: 'domain',
        name: 'DomainManagement',
        component: () => import('../views/domain/index.vue'),
        meta: { title: '域名管理', icon: 'GlobalOutlined' }
      },
      {
        path: 'tls-certificate',
        name: 'CertManagement',
        component: () => import('../views/tls-certificate/index.vue'),
        meta: { title: '证书管理', icon: 'SafetyCertificateOutlined' }
      },
      {
        path: 'plugin',
        name: 'PluginManagement',
        component: () => import('../views/plugin/index.vue'),
        meta: { title: '插件配置', icon: 'WindowsOutlined' }
      },
      {
        path: 'mcp',
        name: 'McpList',
        component: () => import('../views/mcp/index.vue'),
        meta: { title: 'MCP 管理', icon: 'ApiOutlined' }
      },
      {
        path: 'mcp/detail',
        name: 'McpDetail',
        component: () => import('../views/mcp/detail.vue'),
        meta: { title: 'MCP 集成详情', hidden: true }
      },
      {
        path: 'system',
        name: 'SystemSettings',
        component: () => import('../views/system/index.vue'),
        meta: { title: '系统设置', icon: 'SettingOutlined' }
      }
    ]
  }
];

const router = createRouter({
  history: createWebHistory(),
  routes
});

router.beforeEach((to, _, next) => {
  const token = localStorage.getItem('token');
  if (!token && to.path !== '/login') {
    next('/login');
  } else if (token && to.path === '/login') {
    next('/');
  } else {
    next();
  }
});

export default router;
