import axios from 'axios';
import type { AxiosAdapter } from 'axios';

// ==================== 1. 定义 Mock 数据 ====================
const MOCK_DATA: Record<string, any> = {
  // 用户登录
  '/session/login': {
    username: 'admin',
    displayName: '本地体验管理员',
    type: 'admin',
    avatarUrl: 'https://api.dicebear.com/7.x/bottts/svg?seed=Galax'
  },
  // 用户登录信息接口
  '/user/info': {
    username: 'admin',
    displayName: '本地体验管理员',
    type: 'admin',
    avatarUrl: 'https://api.dicebear.com/7.x/bottts/svg?seed=Galax'
  },
  // 系统基本配置
  '/system/config': {
    "console.version": "1.0.0-mock",
    "login.mock": "true"
  },
  // 系统信息
  '/system/info': {
    version: '1.0.0-mock',
    platform: 'mock-platform'
  },
  // Wasm 插件列表
  '/v1/wasm-plugins': [
    {
      name: 'AddRequestHeader',
      title: '添加请求头 (AddRequestHeader)',
      description: '在请求向下游转发前，向请求中添加指定的 HTTP 请求头。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'AddResponseHeader',
      title: '添加响应头 (AddResponseHeader)',
      description: '向客户端返回的响应中添加指定的 HTTP 响应头。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'ApiSignature',
      title: 'API 签名认证 (ApiSignature)',
      description: '基于 App Key 和 Secret 对请求进行签名认证，防止请求被篡改。',
      category: 'auth',
      enabled: false,
      builtIn: true
    },
    {
      name: 'CircuitBreaker',
      title: '服务熔断 (CircuitBreaker)',
      description: '在下游服务出现持续高错误率或慢调用时自动熔断保护，快速返回降级响应。',
      category: 'security',
      enabled: false,
      builtIn: true
    },
    {
      name: 'Cors',
      title: '跨域配置 (Cors)',
      description: '为网关提供跨域访问支持，可动态配置 Allow-Origin、Methods 等头部。',
      category: 'security',
      enabled: false,
      builtIn: true
    },
    {
      name: 'GrayRelease',
      title: '灰度发布 (GrayRelease)',
      description: '根据指定的 Header 字段判断并路由到对应的灰度版本服务中。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'IPRestriction',
      title: 'IP 访问控制 (IPRestriction)',
      description: '通过设置 IP 白名单或黑名单，限制特定 IP 或网段的访问。',
      category: 'security',
      enabled: false,
      builtIn: true
    },
    {
      name: 'RateLimit',
      title: '限流保护 (RateLimit)',
      description: '提供令牌桶和滑动窗口算法限流，支持按 IP 或 Header 维度细粒度限流。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'Redirect',
      title: '重定向 (Redirect)',
      description: '将请求重定向到指定的目标 Location URL，支持 301/302/307/308 等状态码。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'RemoveRequestHeader',
      title: '删除请求头 (RemoveRequestHeader)',
      description: '在向下游转发请求前，删除指定的敏感或非必要 HTTP 请求头。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'RemoveResponseHeader',
      title: '删除响应头 (RemoveResponseHeader)',
      description: '在将响应返回客户端前，删除指定的敏感或非必要 HTTP 响应头。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'RequestId',
      title: '请求 ID 注入 (RequestId)',
      description: '自动生成并注入全局唯一的请求 ID（支持 UUID 和 Short UUID），便于全链路追踪。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'RequestSizeLimit',
      title: '请求体大小限制 (RequestSizeLimit)',
      description: '限制请求体的大小，防止客户端发送超大请求导致网关内存膨胀。',
      category: 'security',
      enabled: false,
      builtIn: true
    },
    {
      name: 'SetRequestHeader',
      title: '设置请求头 (SetRequestHeader)',
      description: '强制设置指定的 HTTP 请求头，如果存在则直接覆盖。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    },
    {
      name: 'SetResponseHeader',
      title: '设置响应头 (SetResponseHeader)',
      description: '强制设置指定的 HTTP 响应头，如果存在则直接覆盖。',
      category: 'traffic',
      enabled: false,
      builtIn: true
    }
  ],
  // 全局已启用插件
  '/v1/global/plugin-instances': [],
  
  // 服务列表 mock 数据
  '/v1/services': [
    {
      name: 'galax-portal-service',
      port: 80,
      namespace: 'default',
      type: 'Static',
      endpoints: ['192.168.1.10:80', '192.168.1.11:80'],
      instances: [
        { ip: '192.168.1.10', port: 80, weight: 100, healthy: true, protocol: 'HTTP' },
        { ip: '192.168.1.11', port: 80, weight: 100, healthy: true, protocol: 'HTTP' }
      ]
    },
    {
      name: 'galax-auth-service',
      port: 8080,
      namespace: 'security',
      type: 'Nacos',
      endpoints: ['192.168.2.5:8080', '192.168.2.6:8080'],
      instances: [
        { ip: '192.168.2.5', port: 8080, weight: 80, healthy: true, protocol: 'HTTP' },
        { ip: '192.168.2.6', port: 8080, weight: 20, healthy: false, protocol: 'HTTP' }
      ]
    },
    {
      name: 'ai-core-service',
      port: 443,
      namespace: 'ai-system',
      type: 'Nacos',
      endpoints: ['10.244.1.12:443', '10.244.1.13:443'],
      instances: [
        { ip: '10.244.1.12', port: 443, weight: 100, healthy: true, protocol: 'HTTPS' },
        { ip: '10.244.1.13', port: 443, weight: 100, healthy: true, protocol: 'HTTPS' }
      ]
    }
  ],
  
  // 路由列表 mock 数据
  '/v1/routes': [
    {
      name: 'route-portal',
      domains: ['galax.com'],
      paths: ['/home', '/about'],
      services: [{ name: 'galax-portal-service', port: 80 }],
      status: '已生效',
      routePredicates: 'PRE'
    },
    {
      name: 'route-auth',
      domains: ['api.galax.com'],
      paths: ['/v1/auth'],
      services: [{ name: 'galax-auth-service', port: 8080 }],
      status: '已生效',
      routePredicates: 'EQUAL'
    }
  ],
  
  // 域名列表 mock 数据
  '/v1/domains': [
    {
      name: 'galax.com',
      certStatus: '已配置',
      createTime: '2026-07-01 10:00:00'
    },
    {
      name: 'api.galax.com',
      certStatus: '已配置',
      createTime: '2026-07-02 11:30:00'
    },
    {
      name: 'console.galax.com',
      certStatus: '未配置',
      createTime: '2026-07-05 16:45:00'
    }
  ],
  
  // 服务来源列表 mock 数据
  '/v1/service-sources': [],
  
  // 消费者列表 mock 数据
  '/v1/consumers': [],
  
  // 证书列表 mock 数据
  '/v1/tls-certificates': [
    {
      name: 'galax-ssl-cert',
      domains: ['galax.com', '*.galax.com'],
      expireTime: '2027-07-07 23:59:59'
    }
  ],
  
  // 网关配置
  '/system/higress-config': { config: '' },
};

// ==================== 2. 自定义 Mock 拦截适配器 ====================
const customAdapter: AxiosAdapter = (config) => {
  const urlWithoutParams = config.url?.split('?')[0] || '';
  const mockPath = urlWithoutParams.replace(/^\/api/, '');

  if (MOCK_DATA[mockPath] !== undefined) {
    return Promise.resolve({
      data: {
        code: 200,
        data: MOCK_DATA[mockPath],
        message: 'success'
      },
      status: 200,
      statusText: 'OK',
      headers: {},
      config,
    });
  }

  const defaultAdapter = axios.defaults.adapter;
  if (defaultAdapter) {
    return (defaultAdapter as any)(config);
  }
  return Promise.reject(new Error('No adapter found'));
};

// ==================== 3. 创建 Axios 实例并应用适配器 ====================
const request = axios.create({
  timeout: 5 * 1000,
  baseURL: import.meta.env.DEV ? '/api' : '',
  headers: {
    'Content-Type': 'application/json',
  },
  adapter: customAdapter as any,
});

request.interceptors.request.use((config) => {
  const token = localStorage.getItem('token') || 'mock-token-123456';
  if (token) {
    config.headers = {
      Authorization: token,
      ...config.headers,
    } as any;
  }
  return config;
});

request.interceptors.response.use(
  (response) => {
    const { status, data } = response;
    const statusCategory = Math.floor(status / 100);
    if (statusCategory === 2) {
      if (data && data.data) {
        return Promise.resolve(data.data);
      }
      return Promise.resolve(data);
    }
    return Promise.resolve(response);
  },
  (error) => {
    if (error.response) {
      const { status } = error.response;
      if (status === 401) {
        localStorage.removeItem('token');
        window.location.href = '/login';
        return;
      }
    }
    return Promise.reject(error);
  }
);

export default request;
