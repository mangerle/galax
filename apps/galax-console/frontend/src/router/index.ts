import { createRouter, createWebHistory } from 'vue-router';
import type { RouteRecordRaw } from 'vue-router';
import { message } from 'ant-design-vue';
import Layout from '../views/layout/index.vue';
import { useNodeStore } from '../stores/node';
import { useUserStore } from '../stores/user';
import { authApi } from '../api/console';
import {
  registerSelectedNodeProvider,
  registerUnauthorizedHandler,
  resetUnauthorizedRedirectLock,
} from '../utils/request';
import { NAV_GROUPS } from './navigation';
import { finishRouteProgress, startRouteProgress } from '../utils/routeProgress';

const navRoutes: RouteRecordRaw[] = NAV_GROUPS.flatMap((group) =>
  group.items.map((item) => ({
    path: item.path.replace(/^\//, ''),
    name: item.name,
    component: item.component,
    meta: {
      title: item.title,
      group: group.key,
      requireAdmin: item.requireAdmin === true,
    },
  }))
);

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
      ...navRoutes,
      {
        path: 'mcp/detail',
        name: 'McpDetail',
        component: () => import('../views/mcp/detail.vue'),
        meta: { title: 'MCP 集成详情', hidden: true, activeMenu: '/mcp' }
      },
      {
        path: 'forbidden',
        name: 'Forbidden',
        component: () => import('../views/error/Forbidden.vue'),
        meta: { title: '无访问权限', hidden: true }
      },
      {
        path: ':pathMatch(.*)*',
        name: 'NotFound',
        component: () => import('../views/error/NotFound.vue'),
        meta: { title: '页面不存在', hidden: true }
      }
    ]
  }
];

const router = createRouter({
  history: createWebHistory(),
  routes
});

registerSelectedNodeProvider(() => useNodeStore().selectedNodeId);

registerUnauthorizedHandler(() => {
  useUserStore().reset();
  const currentPath = router.currentRoute.value.fullPath;
  const query = currentPath && currentPath !== '/' && !currentPath.startsWith('/login')
    ? { redirect: currentPath }
    : undefined;
  void router.replace({ path: '/login', query }).finally(() => {
    resetUnauthorizedRedirectLock();
  });
});

router.beforeEach(async (to, from, next) => {
  if (to.path !== from.path || to.name !== from.name) {
    startRouteProgress();
  }
  const token = localStorage.getItem('token');
  if (!token) {
    useUserStore().reset();
    if (to.path === '/login') {
      next();
    } else {
      next({ path: '/login', query: to.fullPath !== '/' ? { redirect: to.fullPath } : undefined });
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
    } catch (error) {
      const status = (error as { response?: { status?: number } })?.response?.status;
      // 401 已由响应拦截器清理状态并跳转登录页；非 401 故障给出反馈并保留未初始化状态，
      // 下次导航继续重试，避免管理员权限在会话期间永久丢失。
      if (status === 401) {
        finishRouteProgress();
        next(false);
        return;
      }
      message.error('加载当前用户信息失败，请稍后刷新重试');
    }
  }
  // 管理员权限校验:普通用户访问 admin 路由进入无权限提示页
  if (to.meta?.requireAdmin && !userStore.isAdmin()) {
    next('/forbidden');
    return;
  }
  next();
});

router.afterEach((to) => {
  finishRouteProgress();
  const title = typeof to.meta?.title === 'string' ? to.meta.title : '';
  document.title = title ? `${title} - Galax 控制台` : 'Galax 控制台';
});

router.onError(() => {
  finishRouteProgress();
});

export default router;
