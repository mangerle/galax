import type { Component } from 'vue';
import type { RouteRecordSingleView } from 'vue-router';
import {
  ApiOutlined,
  AppstoreOutlined,
  AuditOutlined,
  CloudServerOutlined,
  ClusterOutlined,
  DashboardOutlined,
  DeploymentUnitOutlined,
  DesktopOutlined,
  FolderOutlined,
  GlobalOutlined,
  RadarChartOutlined,
  SafetyCertificateOutlined,
  SettingOutlined,
  SwapOutlined,
  TeamOutlined,
  UnorderedListOutlined,
} from '@ant-design/icons-vue';

type LazyRouteView = NonNullable<RouteRecordSingleView['component']>;

/** 侧边栏导航项定义。 */
export interface NavItem {
  /** 绝对路径，同时作为侧边栏菜单 key */
  path: string;
  /** 路由名称 */
  name: string;
  title: string;
  icon: Component;
  component: LazyRouteView;
  /** 是否仅管理员可见可访问 */
  requireAdmin?: boolean;
}

/** 侧边栏导航分组。 */
export interface NavGroup {
  key: string;
  title: string;
  icon: Component;
  items: NavItem[];
}

/**
 * 导航与路由的单一配置源。
 *
 * 侧边栏菜单、图标、管理员可见性与路由表均由此生成，避免路由 meta 与布局图标表双源维护漂移。
 */
export const NAV_GROUPS: NavGroup[] = [
  {
    key: 'overview',
    title: '概览',
    icon: DesktopOutlined,
    items: [
      {
        path: '/dashboard',
        name: 'Dashboard',
        title: '监控面板',
        icon: DashboardOutlined,
        component: () => import('../views/dashboard/index.vue'),
      },
      {
        path: '/traffic-tap',
        name: 'TrafficTap',
        title: '实时流量透视',
        icon: RadarChartOutlined,
        component: () => import('../views/traffic-tap/index.vue'),
        // 流量透视接口已 admin-only(router.rs):菜单与路由同步收敛,user 不可见
        requireAdmin: true,
      },
    ],
  },
  {
    key: 'traffic',
    title: '流量接入',
    icon: DeploymentUnitOutlined,
    items: [
      {
        path: '/discovery',
        name: 'DiscoverySources',
        title: '服务来源',
        icon: CloudServerOutlined,
        component: () => import('../views/discovery/index.vue'),
        // 发现源接口已 admin-only(server/router.rs):菜单与路由同步收敛,user 不可见
        requireAdmin: true,
      },
      {
        path: '/service',
        name: 'ServiceList',
        title: '服务列表',
        icon: UnorderedListOutlined,
        component: () => import('../views/service/index.vue'),
      },
      {
        path: '/route',
        name: 'RouteConfig',
        title: '路由配置',
        icon: DeploymentUnitOutlined,
        component: () => import('../views/route/index.vue'),
      },
      {
        path: '/static-site',
        name: 'StaticSiteManagement',
        title: '静态站点',
        icon: FolderOutlined,
        component: () => import('../views/static-site/index.vue'),
        // 静态站点完整 CRUD 仅 admin 可访问(root 指向宿主机目录):菜单与路由同步收敛,user 不可见
        requireAdmin: true,
      },
      {
        path: '/domain',
        name: 'DomainManagement',
        title: '域名管理',
        icon: GlobalOutlined,
        component: () => import('../views/domain/index.vue'),
      },
      {
        path: '/tls-certificate',
        name: 'CertManagement',
        title: '证书管理',
        icon: SafetyCertificateOutlined,
        component: () => import('../views/tls-certificate/index.vue'),
        // 证书含 TLS 私钥,后端接口已 admin-only:路由与菜单同步收敛,user 角色不可见
        requireAdmin: true,
      },
    ],
  },
  {
    key: 'extensions',
    title: '扩展能力',
    icon: AppstoreOutlined,
    items: [
      {
        path: '/plugin',
        name: 'PluginManagement',
        title: '插件配置',
        icon: AppstoreOutlined,
        component: () => import('../views/plugin/index.vue'),
      },
      {
        path: '/mcp',
        name: 'McpList',
        title: 'MCP 管理',
        icon: ApiOutlined,
        component: () => import('../views/mcp/index.vue'),
      },
      {
        path: '/grpc-transcode',
        name: 'GrpcTranscode',
        title: 'gRPC 自动转码',
        icon: SwapOutlined,
        component: () => import('../views/grpc-transcode/index.vue'),
      },
    ],
  },
  {
    key: 'system',
    title: '系统管理',
    icon: SettingOutlined,
    items: [
      {
        path: '/cluster-nodes',
        name: 'ClusterNodes',
        title: '集群节点',
        icon: ClusterOutlined,
        component: () => import('../views/cluster-node/index.vue'),
        // 节点概览含内部运行态地址与失败实体明细，后端已 admin-only
        requireAdmin: true,
      },
      {
        path: '/user',
        name: 'UserManagement',
        title: '用户管理',
        icon: TeamOutlined,
        component: () => import('../views/user/index.vue'),
        requireAdmin: true,
      },
      {
        path: '/audit-log',
        name: 'AuditLog',
        title: '审计日志',
        icon: AuditOutlined,
        component: () => import('../views/audit-log/index.vue'),
        // 审计日志接口已 admin-only：菜单与路由同步收敛，user 角色不可见
        requireAdmin: true,
      },
      {
        path: '/system',
        name: 'SystemSettings',
        title: '系统设置',
        icon: SettingOutlined,
        component: () => import('../views/system/index.vue'),
        // 系统信息/指标接口已 admin-only
        requireAdmin: true,
      },
    ],
  },
];
