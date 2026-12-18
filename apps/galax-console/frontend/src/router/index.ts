import { createRouter, createWebHistory } from 'vue-router';
import type { RouteRecordRaw } from 'vue-router';
import Layout from '../views/layout/index.vue';
import { useUserStore } from '../stores/user';
import { authApi } from '../api/console';
import { registerUnauthorizedHandler } from '../utils/request';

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
        path: 'discovery',
        name: 'DiscoverySources',
        component: () => import('../views/discovery/index.vue'),
        // 发现源接口已 admin-only(server/router.rs):菜单与路由同步收敛,user 不可见
        meta: { title: '服务来源', icon: 'CloudServerOutlined', requireAdmin: true }
      },
      {
        path: 'service',
        name: 'ServiceList',
        component: () => import('../views/service/index.vue'),
        meta: { title: '服务列表', icon: 'UnorderedListOutlined' }
      },
      {
        path: 'route',
        name: 'RouteConfig',
        component: () => import('../views/route/index.vue'),
        meta: { title: '路由配置', icon: 'DeploymentUnitOutlined' }
      },
      {
        path: 'static-site',
        name: 'StaticSiteManagement',
        component: () => import('../views/static-site/index.vue'),
        // 静态站点完整 CRUD 仅 admin 可访问(root 指向宿主机目录):菜单与路由同步收敛,user 不可见
        meta: { title: '静态站点', icon: 'FolderOutlined', requireAdmin: true }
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
        meta: { title: 'MCP 集成详情', hidden: true, activeMenu: '/mcp' }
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
        // 证书含 TLS 私钥,后端接口已 admin-only:路由与菜单同步收敛,user 角色不可见
        meta: { title: '证书管理', icon: 'SafetyCertificateOutlined', requireAdmin: true }
      },
      {
        path: 'plugin',
        name: 'PluginManagement',
        component: () => import('../views/plugin/index.vue'),
        meta: { title: '插件配置', icon: 'AppstoreOutlined' }
      },
      {
        path: 'system',
        name: 'SystemSettings',
        component: () => import('../views/system/index.vue'),
        // 系统信息接口为 admin-only；指标接口 any 可访问，本设置页整体 requireAdmin
        meta: { title: '系统设置', icon: 'SettingOutlined', requireAdmin: true }
      },
      {
        path: 'user',
        name: 'UserManagement',
        component: () => import('../views/user/index.vue'),
        meta: { title: '用户管理', icon: 'TeamOutlined', requireAdmin: true }
      }
    ]
  },
  {
    path: '/:pathMatch(.*)*',
    redirect: '/dashboard'
  }
];

const router = createRouter({
  history: createWebHistory(),
  routes
});

registerUnauthorizedHandler(() => {
  useUserStore().reset();
});

router.beforeEach(async (to, _, next) => {
  const token = localStorage.getItem('token');
  if (!token) {
    useUserStore().reset();
    if (to.path === '/login') {
      next();
    } else {
      next('/login');
    }
    return;
  }
  if (to.path === '/login') {
    next('/');
    return;
  }
  // 刷新后恢复当前用户信息(路由守卫先于组件 mount,确保 isAdmin 判断可靠)
  const userStore = useUserStore();
  if (!userStore.initialized) {
    try {
      const info = await authApi.userInfo();
      if (info) {
        userStore.updateCurrentUser(info);
        userStore.initialized = true;
      }
    } catch {
      // 401 已由响应拦截器清理状态并跳转登录页；非 401 瞬时错误不得置 initialized=true，
      // 否则整个会话期间不再重试拉取用户信息，会导致管理员权限永久丢失。
    }
  }
  // 管理员权限校验:普通用户访问 admin 路由重定向回首页
  if (to.meta?.requireAdmin && !userStore.isAdmin()) {
    next('/');
    return;
  }
  next();
});

export default router;
