import axios, { AxiosHeaders, type AxiosRequestConfig } from 'axios';

// 未授权(401)统一回调钩子，由应用入口注入以同步重置用户 Pinia 状态并执行 SPA 路由跳转，避免模块循环依赖。
let unauthorizedHandler: (() => void) | null = null;
// 当前选中节点读取钩子，优先从 Pinia nodeStore 读取，解耦对 localStorage 的隐式依赖。
let selectedNodeProvider: (() => string | null) | null = null;
// 单飞跳转锁：防止并发请求同时返回 401 时触发多次重复跳转。
let redirectingToLogin = false;

export function registerUnauthorizedHandler(handler: () => void): void {
  unauthorizedHandler = handler;
}

export function registerSelectedNodeProvider(provider: () => string | null): void {
  selectedNodeProvider = provider;
}

/** 认证恢复（如重新登录成功）后复位 401 跳转锁。 */
export function resetUnauthorizedRedirectLock(): void {
  redirectingToLogin = false;
}

const request = axios.create({
  // 远程拉取 OpenAPI 规范或探测注册中心实例可能超过 5 秒，默认放宽至 15 秒。
  timeout: 15 * 1000,
  baseURL: '/api',
  headers: {
    'Content-Type': 'application/json',
  },
});

// 这些 GET 接口返回运行态数据，支持通过 node_id 选择节点或集群聚合视图。
const RUNTIME_GET_PATH_PREFIXES = [
  '/system/metrics',
  '/system/config-status',
  '/system/info',
  '/services',
  '/discovery-sources',
  '/mcp/services',
];

request.interceptors.request.use((config) => {
  const token = localStorage.getItem('token');
  if (token) {
    const headers = AxiosHeaders.from(config.headers);
    headers.set('Authorization', `Bearer ${token}`);
    config.headers = headers;
  }
  const method = (config.method ?? 'get').toLowerCase();
  const selectedNodeId = selectedNodeProvider
    ? selectedNodeProvider()
    : localStorage.getItem('selectedNodeId');
  if (
    method === 'get' &&
    selectedNodeId &&
    selectedNodeId !== 'auto' &&
    config.url &&
    RUNTIME_GET_PATH_PREFIXES.some((prefix) => config.url!.startsWith(prefix))
  ) {
    const baseParams =
      config.params && typeof config.params === 'object' && !(config.params instanceof URLSearchParams)
        ? { ...config.params }
        : {};
    config.params = { ...baseParams, node_id: selectedNodeId };
  }
  return config;
});

/** 统一处理 401 未授权响应：清除本地令牌并触发登出跳转（供 axios 与 fetch SSE 共用）。 */
export function handleUnauthorizedResponse(): void {
  localStorage.removeItem('token');
  // 登录页的 401 是密码错误，不跳转，让 error 传递给调用方显示提示
  if (!window.location.pathname.includes('/login') && !redirectingToLogin) {
    redirectingToLogin = true;
    if (unauthorizedHandler) {
      unauthorizedHandler();
    } else {
      window.location.href = '/login';
    }
  }
}

request.interceptors.response.use(
  (response) => {
    const { status, data } = response;
    const statusCategory = Math.floor(status / 100);
    if (statusCategory === 2) {
      if (data && typeof data === 'object' && 'data' in data) {
        return Promise.resolve(data.data);
      }
      return Promise.resolve(data);
    }
    return Promise.resolve(response);
  },
  (error) => {
    if (error.response) {
      const { status, data } = error.response;
      if (data && typeof data === 'object' && typeof data.message === 'string' && data.message) {
        error.message = data.message;
      }
      if (status === 401) {
        handleUnauthorizedResponse();
        return Promise.reject(error);
      }
    }
    return Promise.reject(error);
  }
);

/**
 * 强类型 HTTP 客户端：与响应拦截器解包 `ApiResponse.data` 的行为保持类型一致，
 * 消除 API 层满屏 `as unknown as Promise<T>` 双重强转。
 */
export const http = {
  get<T>(url: string, config?: AxiosRequestConfig): Promise<T> {
    return request.get(url, config) as Promise<T>;
  },
  post<T = void>(url: string, data?: unknown, config?: AxiosRequestConfig): Promise<T> {
    return request.post(url, data, config) as Promise<T>;
  },
  put<T = void>(url: string, data?: unknown, config?: AxiosRequestConfig): Promise<T> {
    return request.put(url, data, config) as Promise<T>;
  },
  delete<T = void>(url: string, config?: AxiosRequestConfig): Promise<T> {
    return request.delete(url, config) as Promise<T>;
  },
};

/** 从 Axios 或标准 Error 中提取可读的后端错误描述。 */
export function getErrorMessage(error: unknown, fallback = '操作失败'): string {
  if (error && typeof error === 'object') {
    const errObj = error as { response?: { data?: { message?: string } }; message?: string };
    const backendMsg = errObj.response?.data?.message;
    if (typeof backendMsg === 'string' && backendMsg.trim()) {
      return backendMsg;
    }
    if (typeof errObj.message === 'string' && errObj.message.trim()) {
      return errObj.message;
    }
  }
  return fallback;
}

export default request;
